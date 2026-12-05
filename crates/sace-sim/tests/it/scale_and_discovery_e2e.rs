//! Field-trial regressions at monorepo scale (61k files / 315k symbols, 10-agent deployment):
//!
//! 1. `export_surgical` is `O(S log S + k)` (was `O(C × S)`: 7+ minutes), and the MCP
//!    `export_git (surgical)` path loads ONLY the `k` changed containers from the `SQLite` delta
//!    chain (`changed_containers_between`), checked against the full-diff oracle for every edit
//!    kind.
//! 2. `run_tests` sparse overlay materialization: huge untouched dirs are single symlinks, big
//!    untouched files hard links, no file-count / byte cap, `repo_root` untouched, no leaks.
//! 3. Refactoring `rename_symbol`: definition + every caller + import lines in ONE call, real
//!    `tsgo` / `node --test` and `cargo test`, and a concurrent old-name caller caught at Phase 2.
//! 4. BM25 `search_symbols` `semantic` / `hybrid` modes for product terms (`"scale ticket"`),
//!    coherent across creates / renames / deletes / `VACUUM` / legacy-DB backfill.
//! 5. Agent ergonomics: reads by commit SHA, `path` / `external_imports` / `edge_kinds` /
//!    `coverage` on hits, the `external_imports: []` wipe guard, per-agent commit authorship.

use crate::authoring_and_tests_e2e::{
    TS_CONFIG, TS_RESOLVE_HOOK, rs_adapter, ts_adapter, unique_tmp, workspace_root, write_files,
};
use crate::bench_timer;
use sace_engine::search::SearchFilter;
use sace_engine::slice::text_changed_containers;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore};
use sace_model::{Container, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use sace_sgp::{SgpServer, ToolRequest};
use sace_sim::{MockAdapter, MockBody, make_symbol};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

// ─────────────────────────────────────────────────────────────────────────────────────────
// Harness
// ─────────────────────────────────────────────────────────────────────────────────────────

/// In-process `sace-sgp` server over a boxed store, called as named sessions.
struct Mcp<'a> {
    server: SgpServer,
    store: Box<dyn ObjectStore>,
    adapter: &'a dyn LanguageAdapter,
}

impl<'a> Mcp<'a> {
    fn new(
        store: Box<dyn ObjectStore>,
        adapter: &'a dyn LanguageAdapter,
        repo: Option<&Path>,
    ) -> Self {
        let mut server = SgpServer::new(3, 64);
        if let Some(r) = repo {
            server = server.with_repo_root(r);
        }
        Self {
            server,
            store,
            adapter,
        }
    }

    fn call(&mut self, session: &str, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut *self.store,
            self.adapter,
            &ToolRequest {
                session_id: session.to_string(),
                tool: tool.to_string(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, session: &str, tool: &str, params: Value) -> Value {
        let (ok, r) = self.call(session, tool, params);
        assert!(ok, "`{tool}` ({session}) failed: {r:#}");
        r
    }

    fn err(&mut self, session: &str, tool: &str, params: Value) -> String {
        let (ok, r) = self.call(session, tool, params);
        assert!(!ok, "`{tool}` ({session}) unexpectedly succeeded: {r:#}");
        r["error"].as_str().unwrap_or_default().to_string()
    }

    fn begin(&mut self, session: &str) -> u64 {
        self.ok(session, "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .unwrap()
    }

    fn head_commit(&self) -> sace_model::Commit {
        let cid = self.store.get_ref("main").unwrap();
        self.store.get_commit(&cid).unwrap()
    }

    fn head(&self) -> Snapshot {
        self.store
            .get_snapshot(&self.head_commit().snapshot_id)
            .unwrap()
    }
}

fn ms_since(t: std::time::Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// `MockAdapter` monorepo: `containers` files `pkg<c/100>/m<c>.mock`, `per` symbols each.
/// Odd containers' first symbol calls the previous container's second symbol (depth-1 refs, so
/// dependency closures stay `O(1)` per container); symbol `per-1` of every container is a leaf
/// nobody references.
fn mock_monorepo(containers: usize, per: usize) -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut ctrs = BTreeMap::new();
    for c in 0..containers {
        let cid = format!("c{c}");
        let mut members = Vec::new();
        for j in 0..per {
            let sid = format!("s{c}_{j}");
            let mut body = MockBody::default();
            if j == 0 && c % 2 == 1 && per > 1 {
                body.expected_contracts
                    .insert(format!("s{}_1", c - 1), "1.0".into());
            }
            let sv = make_symbol(
                &sid,
                &format!("fn{c}x{j}"),
                "value",
                &cid,
                "1.0",
                &body,
                u64::try_from(j).unwrap(),
                None,
            );
            members.push(sid.clone());
            syms.insert(sid, sv);
        }
        let mut ctr = Container::new(
            &cid,
            "mock",
            "module",
            format!("pkg{}/m{c}.mock", c / 100),
            false,
        );
        ctr.members = members;
        ctr.rehash();
        ctrs.insert(cid, ctr);
    }
    Snapshot::from_maps(syms, ctrs)
}

/// Every regular file under `dir` (relative path -> bytes; symlinks recorded by target).
fn small_tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(fs::DirEntry::file_name);
        for e in ents {
            let p = e.path();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&p).unwrap();
            if meta.file_type().is_symlink() {
                out.insert(
                    format!("{rel} ->"),
                    fs::read_link(&p)
                        .unwrap()
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec(),
                );
            } else if meta.is_dir() {
                walk(root, &p, out);
            } else if meta.len() > 1024 * 1024 {
                // Big (possibly sparse) blobs: identity by size + mtime + inode, not content.
                #[cfg(unix)]
                let identity = {
                    use std::os::unix::fs::MetadataExt as _;
                    format!("{}:{}:{}", meta.len(), meta.mtime_nsec(), meta.ino())
                };
                // Windows exposes no stable file index on stable Rust: size + last-write time.
                #[cfg(not(unix))]
                let identity = format!("{}:{:?}", meta.len(), meta.modified().unwrap());
                out.insert(rel, identity.into_bytes());
            } else {
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn snapshot_of(store: &dyn ObjectStore, commit: &str) -> Snapshot {
    let c = store.get_commit(commit).unwrap();
    store.get_snapshot(&c.snapshot_id).unwrap()
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 1. Surgical export at scale + O(k) delta-chain oracle
// ─────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn export_surgical_scales_linearly_on_10k_containers_50k_symbols() {
    const CONTAINERS: usize = 10_000;
    const PER: usize = 5;
    let ad = MockAdapter::sound();
    let tmp = unique_tmp("scale_export");
    let base_dir = tmp.join("repo");
    let root = mock_monorepo(CONTAINERS, PER);
    assert_eq!(root.symbols.len(), CONTAINERS * PER);

    let t = bench_timer();
    let written = sace_git::export_full(&ad, &root, &base_dir, true).unwrap();
    assert_eq!(written.len(), CONTAINERS);
    let export_full_ms = ms_since(t);

    let t = bench_timer();
    let mut store = SqliteStore::open(tmp.join("scale.sace.db"), 4).unwrap();
    let root_commit = store.ensure_root(root, "main").unwrap();
    let import_ms = ms_since(t);
    let mut mcp = Mcp::new(Box::new(store), &ad, None);

    // Edit 2 leaf symbols in 2 far-apart files (contract bump: changes the projected text).
    let edited = [
        ("s1234_4", "pkg12/m1234.mock"),
        ("s8765_4", "pkg87/m8765.mock"),
    ];
    let tx = mcp.begin("agent");
    for (sid, _) in edited {
        let body = mcp.head().symbols[sid].body.clone();
        mcp.ok(
            "agent",
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": sid, "body": body, "contract_surface": "1.1" }),
        );
    }
    let committed = mcp.ok("agent", "commit", json!({ "tx_id": tx }));
    let head_commit = committed["commit_id"].as_str().unwrap().to_string();

    // (a) Direct engine call on two FULL 50k-symbol snapshots.
    let base = snapshot_of(&*mcp.store, &root_commit);
    let target = snapshot_of(&*mcp.store, &head_commit);
    let out_dir = tmp.join("out");
    let t = bench_timer();
    let rep = sace_git::export_surgical(&ad, &base, &target, &base_dir, &out_dir).unwrap();
    let surgical_ms = ms_since(t);
    let mut files: Vec<&str> = rep.files_written.iter().map(String::as_str).collect();
    files.sort_unstable();
    assert_eq!(
        files,
        vec!["pkg12/m1234.mock", "pkg87/m8765.mock"],
        "{rep:?}"
    );
    assert!(rep.files_deleted.is_empty());
    assert_eq!(
        small_tree(&out_dir).len(),
        2,
        "export touched more than the 2 files"
    );
    assert!(
        surgical_ms < 2_000.0,
        "export_surgical took {surgical_ms:.0} ms on {CONTAINERS} containers (O(C x S) regression)"
    );

    // (b) The SQLite delta chain bounds the change set in O(k), soundly (oracle: full diff).
    let t = bench_timer();
    let changed = mcp
        .store
        .changed_containers_between(&base.snapshot_id, &target.snapshot_id)
        .unwrap()
        .expect("head descends from root on the delta chain");
    let changed_ms = ms_since(t);
    let oracle = text_changed_containers(&base, &target);
    assert!(changed.is_superset(&oracle), "{changed:?} vs {oracle:?}");
    assert_eq!(changed.len(), 2, "{changed:?}");

    // (c) MCP `export_git (surgical)` IN PLACE: loads only the k containers (+ closure).
    let before = small_tree(&base_dir);
    let t = bench_timer();
    let r = mcp.ok(
        "agent",
        "export_git",
        json!({ "out_dir": base_dir.to_str().unwrap(), "surgical": true, "base_ref": root_commit }),
    );
    let mcp_ms = ms_since(t);
    assert_eq!(r["strategy"], "delta_chain", "{r:#}");
    assert_eq!(r["candidate_containers"], 2, "{r:#}");
    let after = small_tree(&base_dir);
    let diff: Vec<&String> = before
        .keys()
        .filter(|k| before.get(*k) != after.get(*k))
        .collect();
    assert_eq!(diff, vec!["pkg12/m1234.mock", "pkg87/m8765.mock"]);
    for (_, path) in edited {
        assert_eq!(
            fs::read_to_string(base_dir.join(path)).unwrap(),
            fs::read_to_string(out_dir.join(path)).unwrap()
        );
        assert!(
            fs::read_to_string(base_dir.join(path))
                .unwrap()
                .contains(" 1.1\n")
        );
    }
    println!(
        "[scale-export] {CONTAINERS} containers / {} symbols: export_full {export_full_ms:.0} ms, \
         sqlite import {import_ms:.0} ms, export_surgical(full snapshots) {surgical_ms:.1} ms, \
         changed_containers_between {changed_ms:.2} ms, MCP export_git surgical (O(k)) {mcp_ms:.1} ms",
        CONTAINERS * PER
    );
    drop(mcp);
    let _ = fs::remove_dir_all(&tmp);
}

/// One oracle step: a label and the tool calls of one committed tx.
type OracleStep<'s> = (&'s str, Vec<(&'s str, Value)>);

#[test]
fn changed_containers_between_is_a_sound_superset_for_every_edit_kind() {
    let ad = MockAdapter::sound();
    let tmp = unique_tmp("changed_oracle");
    let mut store = SqliteStore::open(tmp.join("o.sace.db"), 4).unwrap();
    let root_commit = store.ensure_root(mock_monorepo(100, 4), "main").unwrap();
    let mut mcp = Mcp::new(Box::new(store), &ad, None);
    let leaf_body = MockBody::default().encode();

    let steps: Vec<OracleStep<'_>> = vec![
        (
            "body/contract edit",
            vec![(
                "write_symbol",
                json!({ "symbol_id": "s5_3", "body": leaf_body, "contract_surface": "1.2" }),
            )],
        ),
        // s0_1 is called from c1: a rename changes c1's derived imports too.
        (
            "cross-file rename",
            vec![(
                "rename_symbol",
                json!({ "symbol_id": "s0_1", "new_name": "renamedZero", "update_references": false }),
            )],
        ),
        (
            "move",
            vec![(
                "move_symbol",
                json!({ "symbol_id": "s7_3", "container_id": "c8" }),
            )],
        ),
        (
            "create container + symbol",
            vec![
                (
                    "create_container",
                    json!({ "path": "pkgnew/fresh.mock", "container_id": "cnew" }),
                ),
                (
                    "create_symbol",
                    json!({ "container_id": "cnew", "body": leaf_body, "display_name": "freshFn", "kind": "function" }),
                ),
            ],
        ),
        (
            "delete container",
            vec![(
                "delete_container",
                json!({ "container_id": "c21", "cascade_symbols": true }),
            )],
        ),
        (
            "imports edit",
            vec![(
                "update_container_imports",
                json!({ "container_id": "c30", "add": ["import ext"] }),
            )],
        ),
    ];
    let mut prev_commit = root_commit.clone();
    for (label, ops) in steps {
        let tx = mcp.begin("oracle");
        for (tool, mut params) in ops {
            params["tx_id"] = json!(tx);
            mcp.ok("oracle", tool, params);
        }
        let c = mcp.ok("oracle", "commit", json!({ "tx_id": tx }));
        let head = c["commit_id"].as_str().unwrap().to_string();
        for from in [&prev_commit, &root_commit] {
            let a = snapshot_of(&*mcp.store, from);
            let b = snapshot_of(&*mcp.store, &head);
            let oracle = text_changed_containers(&a, &b);
            assert!(
                !oracle.is_empty() || from != &prev_commit,
                "{label}: no text change?"
            );
            let changed = mcp
                .store
                .changed_containers_between(&a.snapshot_id, &b.snapshot_id)
                .unwrap()
                .unwrap_or_else(|| panic!("{label}: delta chain not walkable"));
            assert!(
                changed.is_superset(&oracle),
                "{label}: changed_containers_between {changed:?} misses {:?}",
                oracle.difference(&changed).collect::<Vec<_>>()
            );
            // The O(k) scoped export (closure snapshots) writes exactly what the full diff does.
            let base_c = mcp
                .store
                .get_closure_snapshot(&a.snapshot_id, &changed)
                .unwrap();
            let target_c = mcp
                .store
                .get_closure_snapshot(&b.snapshot_id, &changed)
                .unwrap();
            let none = tmp.join("no-base");
            let scoped = sace_git::export_surgical_scoped(
                &ad,
                &base_c,
                &target_c,
                &none,
                &tmp.join(format!("scoped-{label}")),
                Some(&changed),
            )
            .unwrap();
            let full =
                sace_git::export_surgical(&ad, &a, &b, &none, &tmp.join(format!("full-{label}")))
                    .unwrap();
            assert_eq!(scoped.files_written, full.files_written, "{label}");
            assert_eq!(scoped.files_deleted, full.files_deleted, "{label}");
            for f in &full.files_written {
                assert_eq!(
                    fs::read_to_string(tmp.join(format!("scoped-{label}")).join(f)).unwrap(),
                    fs::read_to_string(tmp.join(format!("full-{label}")).join(f)).unwrap(),
                    "{label}: {f}"
                );
            }
        }
        prev_commit = head;
    }
    // Unrelated snapshots (no delta path) are refused, never guessed.
    let other = mock_monorepo(3, 1);
    let other_id = mcp.store.put_snapshot(other).unwrap();
    let head = mcp.head_commit();
    assert!(
        mcp.store
            .changed_containers_between(&other_id, &head.snapshot_id)
            .unwrap()
            .is_none()
    );
    drop(mcp);
    let _ = fs::remove_dir_all(&tmp);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 2. Sparse overlay run_tests
// ─────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn sparse_overlay_run_tests_handles_huge_repo_without_copying_or_mutating() {
    // 2,100 containers (> the 2,048 full-projection threshold => auto picks delta).
    const CONTAINERS: usize = 2_100;
    let ad = MockAdapter::sound();
    let tmp = unique_tmp("sparse_overlay");
    let repo = tmp.join("repo");
    let root = mock_monorepo(CONTAINERS, 2);
    sace_git::export_full(&ad, &root, &repo, true).unwrap();
    // Thousands of untouched sibling files, a giant untouched dir, a huge sparse blob (> the
    // old 512 MB cap), a big hard-link candidate next to the edited file, and root configs.
    for i in 0..3_000 {
        write_files(&repo, &[(&format!("docs/page{i}.md"), "# doc\n")]);
    }
    for i in 0..2_000 {
        write_files(
            &repo,
            &[(
                &format!("node_modules/dep{}/f{i}.js", i % 40),
                "module.exports = 1;\n",
            )],
        );
    }
    fs::create_dir_all(repo.join("assets")).unwrap();
    fs::File::create(repo.join("assets/huge.bin"))
        .unwrap()
        .set_len(600 * 1024 * 1024)
        .unwrap();
    fs::File::create(repo.join("pkg12/fixture.bin"))
        .unwrap()
        .set_len(12 * 1024 * 1024)
        .unwrap();
    // Every package dir is its own package (manifest), like a JS workspace monorepo.
    for p in 0..=(CONTAINERS - 1) / 100 {
        write_files(&repo, &[(&format!("pkg{p}/package.json"), "{}\n")]);
    }
    write_files(
        &repo,
        &[
            ("config.json", "{\"k\":1}\n"),
            (".git/HEAD", "ref: x\n"),
            ("target/junk", "j"),
        ],
    );
    let digest0 = small_tree(&repo);

    let mut store = SqliteStore::open(tmp.join("sparse.sace.db"), 4).unwrap();
    store.ensure_root(root, "main").unwrap();
    let mut mcp = Mcp::new(Box::new(store), &ad, Some(&repo));
    let mut workspaces: Vec<String> = Vec::new();

    let tx = mcp.begin("agent");
    let body = mcp.head().symbols["s1234_1"].body.clone();
    mcp.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "s1234_1", "body": body, "contract_surface": "1.7" }),
    );
    let script = "set -e; grep -q ' 1.7' pkg12/m1234.mock; test ! -L pkg12; test -f pkg12/fixture.bin; \
                  test -L pkg13; test -f pkg13/m1300.mock; test -L docs; test \"$(ls docs | wc -l | tr -d ' ')\" = 3000; \
                  test -L node_modules; test -L assets; test ! -e .git; test ! -e target; cat config.json; \
                  ! grep -q GENERATED pkg12/m1234.mock; echo SPARSE_OK";
    let t = bench_timer();
    let r = mcp.ok(
        "agent",
        "run_tests",
        json!({ "tx_id": tx, "command": "sh", "args": ["-c", script] }),
    );
    let staged_ms = ms_since(t);
    workspaces.push(r["workspace"].as_str().unwrap().to_string());
    assert_eq!(r["passed"], true, "{r:#}");
    assert!(r["stdout"].as_str().unwrap().contains("SPARSE_OK"), "{r:#}");
    assert_eq!(r["projection_mode"], "delta", "{r:#}");
    // The edited file + its one caller's file (c1235 calls s1234_1), nothing else.
    assert_eq!(
        r["files_projected"], 2,
        "only the edited file + its caller are projected: {r:#}"
    );
    // In the touched PACKAGE (pkg12) untouched sources, plus the 12 MB fixture, are cloned as
    // independent inodes (copy-on-write where supported: realpath never escapes into repo_root
    // and writes never reach it); nothing is hard-linked; only small configs count as copied;
    // the 20 untouched packages, docs, node_modules and assets are one symlink each.
    assert_eq!(r["cloned_files"], 100 - 2 + 1, "{r:#}");
    assert_eq!(r["hardlinked_files"], 0, "{r:#}");
    assert_eq!(
        r["copied_files"], 2,
        "config.json + pkg12/package.json: {r:#}"
    );
    assert!(r["copied_bytes"].as_u64().unwrap() < 1024, "{r:#}");
    assert_eq!(r["linked_dirs"], 3 + 20, "{r:#}");
    assert_eq!(r["projection_note"], Value::Null);

    // A staged container delete: its file is absent, its siblings are still there.
    mcp.ok(
        "agent",
        "delete_container",
        json!({ "tx_id": tx, "container_id": "c1235", "cascade_symbols": true }),
    );
    let r = mcp.ok(
        "agent",
        "run_tests",
        json!({ "tx_id": tx, "command": "sh", "args": ["-c", "test ! -e pkg12/m1235.mock && test -f pkg12/m1236.mock && grep -q ' 1.7' pkg12/m1234.mock"] }),
    );
    workspaces.push(r["workspace"].as_str().unwrap().to_string());
    assert_eq!(r["passed"], true, "{r:#}");
    assert_eq!(r["deleted_files"], 1, "{r:#}");

    // Committed ref: delta vs the imported root; `full` stays available on request.
    mcp.ok("agent", "commit", json!({ "tx_id": tx }));
    let r = mcp.ok("agent", "run_tests", json!({ "command": "sh", "args": ["-c", "grep -q ' 1.7' pkg12/m1234.mock && test ! -e pkg12/m1235.mock"] }));
    workspaces.push(r["workspace"].as_str().unwrap().to_string());
    assert_eq!(
        (r["passed"].clone(), r["projection_mode"].clone()),
        (json!(true), json!("delta")),
        "{r:#}"
    );
    let r = mcp.ok(
        "agent",
        "run_tests",
        json!({ "projection": "full", "command": "test", "args": ["-f", "pkg20/m2099.mock"] }),
    );
    workspaces.push(r["workspace"].as_str().unwrap().to_string());
    assert_eq!(
        (r["passed"].clone(), r["projection_mode"].clone()),
        (json!(true), json!("full")),
        "{r:#}"
    );
    assert_eq!(r["files_projected"], CONTAINERS - 1, "{r:#}");
    let bad = mcp.err(
        "agent",
        "run_tests",
        json!({ "projection": "bogus", "command": "true" }),
    );
    assert!(bad.contains("unknown projection"), "{bad}");

    // After gc_sweep reclaims the imported root snapshot (the disk reference), delta planning
    // falls back to a full projection instead of failing. (Known limit, as before this change:
    // without the root, files of containers deleted since import can no longer be told apart
    // from non-source files, so they reappear from repo_root.)
    mcp.ok("agent", "gc_sweep", json!({}));
    let r = mcp.ok(
        "agent",
        "run_tests",
        json!({ "command": "sh", "args": ["-c", "grep -q ' 1.7' pkg12/m1234.mock && test -L docs"] }),
    );
    workspaces.push(r["workspace"].as_str().unwrap().to_string());
    assert_eq!(
        (r["passed"].clone(), r["projection_mode"].clone()),
        (json!(true), json!("full")),
        "{r:#}"
    );
    assert!(
        r["projection_note"]
            .as_str()
            .unwrap()
            .contains("garbage-collected"),
        "{r:#}"
    );
    let tx = mcp.begin("agent");
    let body = mcp.head().symbols["s1236_1"].body.clone();
    mcp.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "s1236_1", "body": body, "contract_surface": "1.9" }),
    );
    let r = mcp.ok(
        "agent",
        "run_tests",
        json!({ "tx_id": tx, "command": "sh", "args": ["-c", "grep -q ' 1.9' pkg12/m1236.mock && grep -q ' 1.7' pkg12/m1234.mock"] }),
    );
    workspaces.push(r["workspace"].as_str().unwrap().to_string());
    assert_eq!(
        (r["passed"].clone(), r["projection_mode"].clone()),
        (json!(true), json!("full")),
        "{r:#}"
    );
    mcp.ok("agent", "abort", json!({ "tx_id": tx }));

    for ws in &workspaces {
        assert!(!Path::new(ws).exists(), "leaked scratch dir {ws}");
    }
    assert_eq!(small_tree(&repo), digest0, "repo_root was mutated");
    println!(
        "[sparse-overlay] staged delta run_tests on {CONTAINERS} files + 5,000 untouched + 612 MB blobs: {staged_ms:.0} ms"
    );
    drop(mcp);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn sparse_overlay_delta_mode_keeps_node_module_resolution_inside_the_workspace() {
    // Node (and tsgo) resolve relative imports from a file's REALPATH: a test file reached
    // through a symlinked dir would import the unedited on-disk sources. Every dir holding a
    // snapshot source is therefore mirrored, with untouched sources copied (cloned), never linked.
    let repo = unique_tmp("sparse_node");
    let tsconfig = TS_CONFIG.replace("[\"src\", \"test\"]", "[\"src\", \"lib\", \"test\"]");
    write_files(
        &repo,
        &[
            (
                "package.json",
                "{ \"name\": \"fx\", \"private\": true, \"type\": \"module\" }\n",
            ),
            ("tsconfig.json", &tsconfig),
            ("ts-resolve.mjs", TS_RESOLVE_HOOK),
            (
                "src/rate.ts",
                "export function rate(): number {\n  return 1;\n}\n",
            ),
            (
                "lib/double.ts",
                "import { rate } from \"../src/rate.js\";\n\nexport function doubled(): number {\n  return rate() * 2;\n}\n",
            ),
            (
                "test/double.test.ts",
                "import { test } from \"node:test\";\nimport assert from \"node:assert/strict\";\nimport { doubled } from \"../lib/double.js\";\n\ntest(\"doubled\", () => {\n  assert.equal(doubled(), 4);\n});\n",
            ),
            ("docs/readme.md", "# docs\n"),
        ],
    );
    crate::symlink(
        workspace_root().join("adapters/ts/node_modules"),
        repo.join("node_modules"),
    );
    let digest0 = small_tree(&repo);
    let ts = ts_adapter(&repo);
    let root = ts.import_repo(repo.to_str().unwrap()).unwrap();
    let tmp = unique_tmp("sparse_node_store");
    let mut store = SqliteStore::open(tmp.join("n.sace.db"), 8).unwrap();
    store.ensure_root(root, "main").unwrap();
    let mut mcp = Mcp::new(Box::new(store), &ts, Some(&repo));
    let node = json!([
        "--import",
        "./ts-resolve.mjs",
        "--test",
        "test/double.test.ts"
    ]);
    let base = mcp.ok(
        "a",
        "run_tests",
        json!({ "projection": "delta", "command": "node", "args": node, "timeout_ms": 120_000 }),
    );
    assert_eq!(base["passed"], false, "rate() is 1 on disk: {base:#}");
    let rate = live_by_name(&mcp.head(), "rate").symbol_id.clone();
    let tx = mcp.begin("a");
    mcp.ok("a", "write_symbol", json!({ "tx_id": tx, "symbol_id": rate, "body": "export function rate(): number {\n  return 2;\n}" }));
    let r = mcp.ok("a", "run_tests", json!({ "tx_id": tx, "projection": "delta", "command": "node", "args": node, "timeout_ms": 120_000 }));
    assert_eq!(r["projection_mode"], "delta", "{r:#}");
    assert_eq!(
        r["passed"], true,
        "the test must see the STAGED rate(), not repo_root's: {r:#}"
    );
    let layout = mcp.ok(
        "a",
        "run_tests",
        json!({ "tx_id": tx, "projection": "delta", "command": "sh", "args": ["-c", "test ! -L test && test ! -L lib && test -L docs && test -L node_modules && grep -q 'return 2' src/rate.ts"] }),
    );
    assert_eq!(layout["passed"], true, "{layout:#}");
    assert_eq!(small_tree(&repo), digest0, "repo_root was mutated");
    drop(mcp);
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&tmp);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 3. Refactoring rename_symbol (TypeScript / tsgo + Rust / cargo)
// ─────────────────────────────────────────────────────────────────────────────────────────

fn live_by_name<'s>(snap: &'s Snapshot, name: &str) -> &'s SymbolVersion {
    snap.live_symbols()
        .map(|(_, sv)| sv)
        .find(|sv| sv.display_name == name)
        .unwrap_or_else(|| {
            let names: Vec<_> = snap
                .live_symbols()
                .map(|(_, sv)| (&sv.display_name, &sv.container_id))
                .collect();
            panic!("no live symbol `{name}` in {names:?}")
        })
}

/// One language's refactoring-rename scenario (see [`rename_case`]).
struct RenameCase<'a> {
    old: &'a str,
    new: &'a str,
    /// An existing symbol a concurrent agent rewrites to call `old`.
    rival_name: &'a str,
    rival_body: &'a str,
    test_cmd: (&'a str, Vec<String>),
    /// `(path, must contain, must not contain)` in the surgical export.
    expect_files: &'a [(&'a str, &'a [&'a str], &'a [&'a str])],
}

fn rename_case(adapter: &dyn LanguageAdapter, repo: &Path, case: &RenameCase<'_>) {
    let RenameCase {
        old,
        new,
        rival_name,
        rival_body,
        ref test_cmd,
        expect_files,
    } = *case;
    let ctx = format!("[rename {old}->{new}]");
    let tmp = unique_tmp("rename_store");
    let root = adapter
        .import_repo(repo.to_str().unwrap())
        .expect("import fixture");
    let mut store = SqliteStore::open(tmp.join("r.sace.db"), 8).unwrap();
    let root_commit = store.ensure_root(root, "main").unwrap();
    let mut mcp = Mcp::new(Box::new(store), adapter, Some(repo));
    let (prog, args) = (test_cmd.0, test_cmd.1.clone());
    let base_run = mcp.ok(
        "a",
        "run_tests",
        json!({ "command": prog, "args": args, "timeout_ms": 240_000 }),
    );
    assert_eq!(
        base_run["passed"], true,
        "{ctx} fixture tests pass before the rename: {base_run:#}"
    );

    let def = live_by_name(&mcp.head(), old).symbol_id.clone();
    let rival = live_by_name(&mcp.head(), rival_name).symbol_id.clone();

    // Agent B opens a tx BEFORE the rename lands and adds a new caller using the OLD name.
    let tx_b = mcp.begin("b");
    let staged_b = mcp.ok(
        "b",
        "write_symbol",
        json!({ "tx_id": tx_b, "symbol_id": rival, "body": rival_body, "include_refs": true }),
    );
    assert!(
        staged_b["refs"].to_string().contains(&def),
        "{ctx} B's new call must resolve to the definition: {staged_b:#}"
    );

    // Agent A: ONE rename_symbol call refactors definition + callers + imports.
    let tx_a = mcp.begin("a");
    let rn = mcp.ok(
        "a",
        "rename_symbol",
        json!({ "tx_id": tx_a, "symbol_id": def, "new_name": new }),
    );
    assert_eq!(rn["old_name"], old, "{rn:#}");
    assert_eq!(rn["new_name"], new);
    assert!(
        rn["definition_occurrences"].as_u64().unwrap() >= 1,
        "{ctx} {rn:#}"
    );
    assert!(
        !rn["updated_callers"].as_array().unwrap().is_empty(),
        "{ctx} {rn:#}"
    );
    assert_eq!(
        rn["advisory_diagnostics"],
        json!([]),
        "{ctx} rename leaves the tx type-clean: {rn:#}"
    );
    let staged_run = mcp.ok(
        "a",
        "run_tests",
        json!({ "tx_id": tx_a, "command": prog, "args": args, "timeout_ms": 240_000 }),
    );
    assert_eq!(
        staged_run["passed"], true,
        "{ctx} staged rename passes the real tests: {staged_run:#}"
    );
    let c = mcp.ok("a", "commit", json!({ "tx_id": tx_a }));
    let head_commit = c["commit_id"].as_str().unwrap().to_string();

    // The committed ref compiles and passes, and the surgical export is the minimal refactor.
    let head_run = mcp.ok(
        "a",
        "run_tests",
        json!({ "command": prog, "args": args, "timeout_ms": 240_000 }),
    );
    assert_eq!(head_run["passed"], true, "{ctx} {head_run:#}");
    let out = tmp.join("export");
    copy_dir(repo, &out);
    let ex = mcp.ok(
        "a",
        "export_git",
        json!({ "out_dir": out.to_str().unwrap(), "surgical": true, "base_ref": root_commit, "ref": head_commit }),
    );
    for (path, must, must_not) in expect_files {
        let text = fs::read_to_string(out.join(path))
            .unwrap_or_else(|e| panic!("{ctx} {path}: {e} {ex:#}"));
        for m in *must {
            assert!(
                text.contains(m),
                "{ctx} {path} lacks `{m}`:\n{text}\n{ex:#}"
            );
        }
        for m in *must_not {
            assert!(!text.contains(m), "{ctx} {path} still has `{m}`:\n{text}");
        }
    }

    // Phase 2: B's concurrent caller still uses the OLD name -> rejected, never landed.
    let (ok, r) = mcp.call("b", "commit", json!({ "tx_id": tx_b }));
    assert!(
        !ok,
        "{ctx} concurrent old-name caller must be caught at Phase 2: {r:#}"
    );
    assert_eq!(
        mcp.head_commit().commit_id,
        head_commit,
        "{ctx} HEAD moved on a rejected commit"
    );
    let _ = mcp.call("b", "abort", json!({ "tx_id": tx_b }));
    drop(mcp);
    let _ = fs::remove_dir_all(&tmp);
}

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap().flatten() {
        let p = e.path();
        let to = dst.join(e.file_name());
        let meta = fs::symlink_metadata(&p).unwrap();
        if meta.file_type().is_symlink() {
            crate::symlink(fs::read_link(&p).unwrap(), &to);
        } else if meta.is_dir() {
            if e.file_name() != "target" {
                copy_dir(&p, &to);
            }
        } else {
            fs::copy(&p, &to).unwrap();
        }
    }
}

#[test]
fn rename_symbol_refactors_definition_and_all_callers_atomically() {
    // ── TypeScript (tsgo validation + node --test + tsgo --noEmit) ──
    let repo = unique_tmp("rename_ts");
    write_files(
        &repo,
        &[
            (
                "package.json",
                "{ \"name\": \"fx\", \"private\": true, \"type\": \"module\" }\n",
            ),
            ("tsconfig.json", TS_CONFIG),
            ("ts-resolve.mjs", TS_RESOLVE_HOOK),
            (
                "src/money.ts",
                "/** addTax adds the 25% addTax rate. */\nexport function addTax(cents: number): number {\n  return Math.round(cents * 1.25);\n}\n",
            ),
            (
                "src/cart.ts",
                "import { addTax } from \"./money.js\";\n\nexport function cartTotal(items: number[]): number {\n  // addTax is applied per line\n  return items.reduce((sum, c) => sum + addTax(c), 0);\n}\n\nexport function label(): string {\n  return \"addTax\";\n}\n",
            ),
            ("src/index.ts", "export { addTax } from \"./money.js\";\n"),
            (
                "src/invoice.ts",
                "import { addTax } from \"./index.js\";\n\nexport function invoiceLine(cents: number): string {\n  return `total ${addTax(cents)} (addTax)`;\n}\n",
            ),
            (
                "test/money.test.ts",
                "import { test } from \"node:test\";\nimport assert from \"node:assert/strict\";\nimport { cartTotal } from \"../src/cart.js\";\nimport { invoiceLine } from \"../src/invoice.js\";\n\ntest(\"tax\", () => {\n  assert.equal(cartTotal([100, 200]), 375);\n  assert.equal(invoiceLine(100), \"total 125 (addTax)\");\n});\n",
            ),
        ],
    );
    crate::symlink(
        workspace_root().join("adapters/ts/node_modules"),
        repo.join("node_modules"),
    );
    let ts = ts_adapter(&repo);
    let tsgo = workspace_root().join("adapters/ts/node_modules/.bin/tsgo");
    let node_test = vec![
        "-c".to_string(),
        format!(
            "'{}' --noEmit -p . && node --import ./ts-resolve.mjs --test test/money.test.ts",
            // Quoted, `/`-separated: the checkout path may hold spaces, and Windows `sh` eats `\`.
            tsgo.display().to_string().replace('\\', "/")
        ),
    ];
    rename_case(
        &ts,
        &repo,
        &RenameCase {
            old: "addTax",
            new: "applyTax",
            rival_name: "label",
            rival_body: "export function label(): string {\n  return \"addTax:\" + addTax(1);\n}",
            test_cmd: ("sh", node_test),
            expect_files: &[
                (
                    "src/money.ts",
                    &[
                        "export function applyTax(cents: number)",
                        "/** addTax adds the 25% addTax rate. */",
                    ],
                    &["function addTax"],
                ),
                (
                    "src/cart.ts",
                    &[
                        "sum + applyTax(c)",
                        "// addTax is applied per line",
                        "return \"addTax\";",
                    ],
                    &["sum + addTax("],
                ),
                (
                    "src/invoice.ts",
                    &[
                        "`total ${applyTax(cents)} (addTax)`",
                        "import { applyTax } from \"./index.js\";",
                    ],
                    &["${addTax(", "{ addTax }"],
                ),
                (
                    "src/index.ts",
                    &["export { applyTax } from \"./money.js\";"],
                    &["{ addTax }"],
                ),
            ],
        },
    );
    let _ = fs::remove_dir_all(&repo);

    // ── Rust (rust adapter validation + cargo test) ──
    let repo = unique_tmp("rename_rs");
    write_files(
        &repo,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
            ),
            (
                "src/lib.rs",
                "//! Tiny calc crate.\n\npub mod money;\npub mod tax;\n",
            ),
            (
                "src/money.rs",
                "/// cents converts whole units into cents.\npub fn cents(units: u64) -> u64 {\n    units * 100\n}\n\npub fn describe() -> String {\n    String::from(\"cents\")\n}\n",
            ),
            (
                "src/tax.rs",
                "use crate::money::cents;\n\npub fn with_tax(units: u64) -> u64 {\n    // cents first, then tax\n    cents(units) + cents(units) / 4\n}\n",
            ),
            (
                "tests/tax.rs",
                "#[test]\nfn tax_is_25_percent() {\n    assert_eq!(calc::tax::with_tax(4), 500);\n    assert_eq!(calc::money::describe(), \"cents\");\n}\n",
            ),
        ],
    );
    let scratch = unique_tmp("rename_rs_scratch");
    let rs = rs_adapter(&scratch);
    rename_case(
        &rs,
        &repo,
        &RenameCase {
            old: "cents",
            new: "to_cents",
            rival_name: "describe",
            rival_body: "pub fn describe() -> String {\n    format!(\"cents:{}\", cents(1))\n}",
            test_cmd: ("cargo", vec!["test".into(), "-q".into()]),
            expect_files: &[
                (
                    "src/money.rs",
                    &[
                        "pub fn to_cents(units: u64) -> u64",
                        "/// cents converts whole units into cents.",
                        "String::from(\"cents\")",
                    ],
                    &["pub fn cents("],
                ),
                (
                    "src/tax.rs",
                    &[
                        "use crate::money::to_cents;",
                        "to_cents(units) + to_cents(units) / 4",
                        "// cents first, then tax",
                    ],
                    &["use crate::money::cents;"],
                ),
            ],
        },
    );
    let _ = fs::remove_dir_all(sace_sgp::test_runner::per_process_target_dir(
        Some(Path::new(&repo)),
        std::process::id(),
    ));
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&scratch);
}

#[test]
fn rename_symbol_is_all_or_nothing_and_legacy_mode_is_metadata_only() {
    let ad = MockAdapter::sound();
    let mut store = MemoryStore::init_with_root(mock_monorepo(4, 2), "main").0;
    store.gc_sweep();
    let mut mcp = Mcp::new(Box::new(store), &ad, None);
    let tx = mcp.begin("a");
    // Not an identifier: refused, tx unchanged.
    let e = mcp.err(
        "a",
        "rename_symbol",
        json!({ "tx_id": tx, "symbol_id": "s0_1", "new_name": "not valid" }),
    );
    assert!(e.contains("not a valid"), "{e}");
    let staged = mcp.server.handle(
        &mut *mcp.store,
        &ad,
        &ToolRequest {
            session_id: "a".into(),
            tool: "commit".into(),
            params: json!({ "tx_id": tx }),
        },
    );
    // A refused rename stages nothing, so the commit is refused too (no empty commit).
    assert!(
        !staged.ok
            && staged.result["error"]
                .as_str()
                .is_some_and(|e| e.contains("no staged changes")),
        "empty tx must not commit after a refused rename: {:?}",
        staged.result
    );
    assert_eq!(
        mcp.head_commit().seq,
        0,
        "HEAD unchanged by the empty commit"
    );
    mcp.ok("a", "abort", json!({ "tx_id": tx }));
    // Legacy metadata-only rename keeps the body byte-for-byte.
    let tx = mcp.begin("a");
    let before = mcp.head().symbols["s0_1"].clone();
    let r = mcp.ok("a", "rename_symbol", json!({ "tx_id": tx, "symbol_id": "s0_1", "new_name": "legacyName", "update_references": false }));
    assert_eq!(r["update_references"], false);
    mcp.ok("a", "commit", json!({ "tx_id": tx }));
    let after = mcp.head().symbols["s0_1"].clone();
    assert_eq!(after.display_name, "legacyName");
    assert_eq!(after.body_hash, before.body_hash);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 4. BM25 semantic / hybrid search
// ─────────────────────────────────────────────────────────────────────────────────────────

fn sym(sid: &str, name: &str, cid: &str, kind: &str, doc: &str, rank: u64) -> SymbolVersion {
    let mut sv = make_symbol(
        sid,
        name,
        "value",
        cid,
        &format!("{name}(): void"),
        &MockBody::default(),
        rank,
        None,
    );
    sv.kind = kind.to_string();
    sv.doc = doc.to_string();
    sv.rehash();
    sv
}

fn search_corpus(fillers: usize) -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut ctrs: BTreeMap<String, Container> = BTreeMap::new();
    let mut add = |cid: &str, path: &str, sv: SymbolVersion| {
        ctrs.entry(cid.to_string())
            .or_insert_with(|| Container::new(cid, "mock", "module", path, false))
            .members
            .push(sv.symbol_id.clone());
        syms.insert(sv.symbol_id.clone(), sv);
    };
    add(
        "k1",
        "apps/kiosk/scale-ticket.tsx",
        sym(
            "t_dialog",
            "ScaleTicketDialog",
            "k1",
            "class",
            "Dialog that prints the weigh slip for a truck",
            0,
        ),
    );
    add(
        "k1",
        "apps/kiosk/scale-ticket.tsx",
        sym("t_state", "useTicketState", "k1", "function", "", 1),
    );
    add(
        "k2",
        "apps/kiosk/receipt.ts",
        sym(
            "t_receipt",
            "print_receipt",
            "k2",
            "function",
            "Prints a scale ticket receipt",
            0,
        ),
    );
    add(
        "o1",
        "services/orders/logging.ts",
        sym("t_log", "logOrderTreeAtFacility", "o1", "function", "", 0),
    );
    add(
        "m1",
        "lib/math/scale.ts",
        sym("t_scale", "Scale", "m1", "struct", "Linear scale helper", 0),
    );
    add(
        "e1",
        "apps/events/booth.ts",
        sym("t_booth", "TicketBooth", "e1", "class", "", 0),
    );
    for i in 0..fillers {
        let cid = format!("f{}", i / 10);
        let path = format!("packages/pkg{}/src/module{}.ts", (i / 10) % 50, i / 10);
        add(
            &cid,
            &path,
            sym(
                &format!("f_{i}"),
                &format!("handleRequest{i}Item"),
                &cid,
                "function",
                "Generic request handler",
                u64::try_from(i % 10).unwrap(),
            ),
        );
    }
    for c in ctrs.values_mut() {
        c.rehash();
    }
    Snapshot::from_maps(syms, ctrs)
}

fn names(r: &Value) -> Vec<String> {
    r["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn bm25_semantic_and_hybrid_search_finds_product_terms_in_ms() {
    let ad = MockAdapter::sound();
    let tmp = unique_tmp("bm25");
    let db = tmp.join("bm25.sace.db");
    let corpus = search_corpus(5_000);
    let mut store = SqliteStore::open(&db, 4).unwrap();
    store.ensure_root(corpus.clone(), "main").unwrap();
    let mut mcp = Mcp::new(Box::new(store), &ad, None);

    // The field report: exact (substring) search finds nothing for a product term.
    let exact = mcp.ok("s", "search_symbols", json!({ "query": "scale ticket" }));
    assert_eq!(names(&exact), Vec::<String>::new());
    let sem = mcp.ok(
        "s",
        "search_symbols",
        json!({ "query": "scale ticket", "mode": "semantic" }),
    );
    let top = names(&sem);
    assert_eq!(top[0], "ScaleTicketDialog", "{sem:#}");
    assert!(
        top[..4].contains(&"useTicketState".to_string()),
        "path match ranks high: {top:?}"
    );
    assert!(
        top[..4].contains(&"print_receipt".to_string()),
        "doc match ranks: {top:?}"
    );
    let hit = &sem["matches"][0];
    assert_eq!(hit["path"], "apps/kiosk/scale-ticket.tsx");
    assert_eq!(hit["source_line"], 1);
    assert!(hit["score"].as_f64().unwrap() > 0.0);
    assert!(hit["doc"].as_str().unwrap().contains("weigh slip"));
    let hyb = mcp.ok(
        "s",
        "search_symbols",
        json!({ "query": "scale ticket", "mode": "hybrid" }),
    );
    assert_eq!(names(&hyb)[0], "ScaleTicketDialog", "{hyb:#}");
    let hyb = mcp.ok(
        "s",
        "search_symbols",
        json!({ "query": "Scale", "mode": "hybrid", "limit": 3 }),
    );
    assert!(names(&hyb).contains(&"Scale".to_string()), "{hyb:#}");
    for (q, want) in [
        ("log order tree", "logOrderTreeAtFacility"),
        ("weigh slip", "ScaleTicketDialog"),
        ("ticket booth", "TicketBooth"),
    ] {
        let r = mcp.ok(
            "s",
            "search_symbols",
            json!({ "query": q, "mode": "semantic" }),
        );
        assert_eq!(
            names(&r).first().map(String::as_str),
            Some(want),
            "{q}: {r:#}"
        );
    }
    // Filters apply before the limit.
    let r = mcp.ok(
        "s",
        "search_symbols",
        json!({ "query": "scale ticket", "mode": "semantic", "path_prefix": "apps/kiosk/" }),
    );
    assert!(
        r["matches"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["path"].as_str().unwrap().starts_with("apps/kiosk/")),
        "{r:#}"
    );
    assert_eq!(names(&r).len(), 3, "{r:#}");
    let r = mcp.ok(
        "s",
        "search_symbols",
        json!({ "query": "scale ticket", "mode": "semantic", "kind": "function" }),
    );
    assert_eq!(names(&r)[0], "useTicketState", "{r:#}");
    assert!(!names(&r).contains(&"ScaleTicketDialog".to_string()));
    let r = mcp.ok(
        "s",
        "search_symbols",
        json!({ "query": "scale ticket", "mode": "semantic", "limit": 1 }),
    );
    assert_eq!(names(&r), vec!["ScaleTicketDialog"]);
    let r = mcp.ok("s", "search_symbols", json!({ "query": "handleRequest4", "kind": "function", "path_prefix": "packages/pkg4/", "limit": 5 }));
    assert_eq!(
        names(&r).len(),
        5,
        "exact mode honours filters before limit: {r:#}"
    );
    assert!(
        r["matches"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["path"].as_str().unwrap().starts_with("packages/pkg4/"))
    );
    assert!(
        mcp.err(
            "s",
            "search_symbols",
            json!({ "query": "x", "mode": "fuzzy" })
        )
        .contains("unknown search mode")
    );

    // Latency: best of 25 (debug build, parallel tests), store level and full MCP round trip.
    let head = mcp.head_commit().snapshot_id;
    let filter = SearchFilter::new(20);
    let mut best = f64::MAX;
    for _ in 0..25 {
        let t = bench_timer();
        let hits = mcp
            .store
            .search_symbols_bm25_in_snapshot(&head, "scale ticket", &filter)
            .unwrap();
        best = best.min(ms_since(t));
        assert_eq!(hits[0].symbol.display_name, "ScaleTicketDialog");
    }
    let mut best_mcp = f64::MAX;
    for _ in 0..10 {
        let t = bench_timer();
        mcp.ok(
            "s",
            "search_symbols",
            json!({ "query": "scale ticket", "mode": "semantic" }),
        );
        best_mcp = best_mcp.min(ms_since(t));
    }
    println!(
        "[bm25] 'scale ticket' over {} symbols: store {best:.3} ms, MCP semantic {best_mcp:.2} ms (best of N)",
        corpus.symbols.len()
    );
    assert!(best < 5.0, "BM25 store search took {best:.3} ms");
    // A broad query matching EVERY filler (5,000 rows): ranking runs on ids only, and only the
    // top `limit` blobs are decoded.
    let mut best_broad = f64::MAX;
    for _ in 0..10 {
        let t = bench_timer();
        let hits = mcp
            .store
            .search_symbols_bm25_in_snapshot(&head, "handle request item", &filter)
            .unwrap();
        best_broad = best_broad.min(ms_since(t));
        assert_eq!(hits.len(), 20);
    }
    println!(
        "[bm25] broad 'handle request item' (5,000 matching rows): store {best_broad:.2} ms (best of 10)"
    );
    assert!(
        best_broad < 50.0,
        "broad BM25 query took {best_broad:.2} ms"
    );

    // Coherent across create / rename / delete commits (O(k) index maintenance).
    let tx = mcp.begin("s");
    mcp.ok("s", "create_symbol", json!({ "tx_id": tx, "container_id": "k1", "body": MockBody::default().encode(), "display_name": "ScaleTicketPrinter", "kind": "class" }));
    mcp.ok("s", "rename_symbol", json!({ "tx_id": tx, "symbol_id": "t_dialog", "new_name": "WeighSlipDialog", "update_references": false }));
    mcp.ok(
        "s",
        "delete_symbol",
        json!({ "tx_id": tx, "symbol_id": "t_log" }),
    );
    mcp.ok("s", "commit", json!({ "tx_id": tx }));
    let check = |mcp: &mut Mcp<'_>, ctx: &str| {
        let r = mcp.ok(
            "s",
            "search_symbols",
            json!({ "query": "scale ticket printer", "mode": "semantic" }),
        );
        assert_eq!(names(&r)[0], "ScaleTicketPrinter", "{ctx}: {r:#}");
        let r = mcp.ok(
            "s",
            "search_symbols",
            json!({ "query": "ScaleTicketDialog", "mode": "semantic" }),
        );
        assert!(
            !names(&r).contains(&"ScaleTicketDialog".to_string()),
            "{ctx}: renamed away: {r:#}"
        );
        let r = mcp.ok(
            "s",
            "search_symbols",
            json!({ "query": "weigh slip dialog", "mode": "semantic" }),
        );
        assert_eq!(names(&r)[0], "WeighSlipDialog", "{ctx}: {r:#}");
        let r = mcp.ok(
            "s",
            "search_symbols",
            json!({ "query": "log order tree", "mode": "semantic" }),
        );
        assert!(
            !names(&r).contains(&"logOrderTreeAtFacility".to_string()),
            "{ctx}: deleted: {r:#}"
        );
    };
    check(&mut mcp, "after commit");
    let semantic_now = names(&mcp.ok(
        "s",
        "search_symbols",
        json!({ "query": "scale ticket", "mode": "semantic" }),
    ));
    drop(mcp);

    // VACUUM keeps the rowid-keyed index valid; a wiped (legacy) index is lazily rebuilt.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("VACUUM;").unwrap();
    }
    let store = SqliteStore::open(&db, 4).unwrap();
    let mut mcp = Mcp::new(Box::new(store), &ad, None);
    check(&mut mcp, "after VACUUM");
    assert_eq!(
        names(&mcp.ok(
            "s",
            "search_symbols",
            json!({ "query": "scale ticket", "mode": "semantic" })
        )),
        semantic_now
    );
    drop(mcp);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "INSERT INTO head_search_fts(head_search_fts) VALUES ('delete-all'); \
             DELETE FROM head_search_fts_ids; DELETE FROM head_search_fts_synced;",
        )
        .unwrap();
    }
    let store = SqliteStore::open(&db, 4).unwrap();
    let mut mcp = Mcp::new(Box::new(store), &ad, None);
    check(&mut mcp, "after legacy backfill");
    assert_eq!(
        names(&mcp.ok(
            "s",
            "search_symbols",
            json!({ "query": "scale ticket", "mode": "semantic" })
        )),
        semantic_now
    );
    drop(mcp);

    // The in-memory reference ranker (MemoryStore) agrees on the top hit.
    let mem = MemoryStore::init_with_root(corpus, "main").0;
    let mut mcp = Mcp::new(Box::new(mem), &ad, None);
    let r = mcp.ok(
        "s",
        "search_symbols",
        json!({ "query": "scale ticket", "mode": "semantic" }),
    );
    assert_eq!(names(&r)[0], "ScaleTicketDialog", "{r:#}");
    let _ = fs::remove_dir_all(&tmp);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 5. Agent ergonomics
// ─────────────────────────────────────────────────────────────────────────────────────────

fn ergonomics_root() -> Snapshot {
    let mut root = mock_monorepo(3, 2);
    // c0 carries verbatim imports; s2_0 holds an UNRESOLVED edge naming fn0x1.
    let c0 = root.containers.get_mut("c0").unwrap();
    c0.external_imports = vec![
        "import ext from \"ext\"".into(),
        "import other from \"other\"".into(),
    ];
    c0.rehash();
    let s = root.symbols.get_mut("s2_0").unwrap();
    s.refs.insert(DependencyEdge {
        to: "./c0::fn0x1".into(),
        kind: EdgeKind::Unresolved,
    });
    s.rehash();
    Snapshot::from_maps(root.symbols, root.containers)
}

#[test]
fn agent_ergonomics_commit_sha_reads_import_wipe_guard_authorship_and_coverage() {
    let ad = MockAdapter::sound();
    let tmp = unique_tmp("ergonomics");
    let mut store = SqliteStore::open(tmp.join("e.sace.db"), 4).unwrap();
    let root_commit = store.ensure_root(ergonomics_root(), "main").unwrap();
    let mut mcp = Mcp::new(Box::new(store), &ad, None);

    // Authorship from MCP `initialize` clientInfo.name (session key stays the session id).
    let init = mcp.server.handle_jsonrpc(
        &mut *mcp.store,
        &ad,
        "sess-7",
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "claude-agent-7", "version": "1" } } }),
    );
    assert!(init.is_some());
    assert_eq!(mcp.server.author_for("sess-7"), "claude-agent-7");
    let tx = mcp.ok("sess-7", "begin_tx", json!({}));
    assert_eq!(tx["agent_id"], "claude-agent-7");
    let tx = tx["tx_id"].as_u64().unwrap();
    mcp.ok("sess-7", "rename_symbol", json!({ "tx_id": tx, "symbol_id": "s1_1", "new_name": "freshName", "update_references": false }));
    let c1 = mcp.ok("sess-7", "commit", json!({ "tx_id": tx }));
    assert_eq!(c1["agent_id"], "claude-agent-7", "{c1:#}");
    let commit1 = c1["commit_id"].as_str().unwrap().to_string();
    // begin_tx(agent_id) overrides per tx.
    let tx = mcp.ok("sess-7", "begin_tx", json!({ "agent_id": "deploy-bot" }))["tx_id"]
        .as_u64()
        .unwrap();
    mcp.ok(
        "sess-7",
        "update_container_imports",
        json!({ "tx_id": tx, "container_id": "c0", "add": ["import third from \"third\""] }),
    );
    let c2 = mcp.ok("sess-7", "commit", json!({ "tx_id": tx }));
    assert_eq!(c2["agent_id"], "deploy-bot", "{c2:#}");

    // Reads by commit SHA (no longer HEAD) across every read tool.
    let h = mcp.ok("x", "head", json!({ "ref": root_commit }));
    assert_eq!(
        (h["resolved_from"].clone(), h["commit_id"].clone()),
        (json!("commit"), json!(root_commit))
    );
    assert_eq!(mcp.ok("x", "head", json!({}))["resolved_from"], "ref");
    let at_root = mcp.ok(
        "x",
        "search_symbols",
        json!({ "query": "fn1x1", "ref": root_commit }),
    );
    assert_eq!(names(&at_root), vec!["fn1x1"]);
    let at_c1 = mcp.ok(
        "x",
        "search_symbols",
        json!({ "query": "freshName", "ref": commit1 }),
    );
    assert_eq!(
        names(&at_c1),
        vec!["freshName"],
        "delta-created names are found at a pinned SHA: {at_c1:#}"
    );
    assert_eq!(
        names(&mcp.ok("x", "search_symbols", json!({ "query": "fn1x1" }))),
        Vec::<String>::new()
    );
    let lc = mcp.ok("x", "list_containers", json!({ "ref": root_commit }));
    assert_eq!(lc["containers"].as_array().unwrap().len(), 3);
    let rs = mcp.ok(
        "x",
        "read_symbol",
        json!({ "symbol_id": "s1_1", "ref": root_commit, "include_imports": true }),
    );
    assert_eq!(rs["symbol"]["display_name"], "fn1x1");
    assert_eq!(rs["path"], "pkg0/m1.mock");
    assert_eq!(rs["container_imports"], json!([]));
    let rs0 = mcp.ok(
        "x",
        "read_symbol",
        json!({ "symbol_id": "s0_1", "include_imports": true }),
    );
    assert_eq!(
        rs0["container_imports"].as_array().unwrap().len(),
        3,
        "{rs0:#}"
    );
    let gg = mcp.ok(
        "x",
        "grep_graph",
        json!({ "pattern": "expected_contracts", "ref": root_commit, "limit": 2 }),
    );
    let g0 = &gg["hits"][0];
    assert!(g0["path"].as_str().unwrap().starts_with("pkg0/"), "{gg:#}");
    assert!(
        g0["container_id"].is_string() && g0["source_line"].is_u64(),
        "{gg:#}"
    );
    assert!(g0["lines"][0]["file_line"].is_u64(), "{gg:#}");

    // read_container: path + external_imports in BOTH modes (and at a SHA).
    for (r, n) in [(json!(root_commit), 2), (json!("main"), 3)] {
        let outline = mcp.ok(
            "x",
            "read_container",
            json!({ "container_id": "c0", "ref": r }),
        );
        assert_eq!(outline["path"], "pkg0/m0.mock");
        assert_eq!(
            outline["external_imports"].as_array().unwrap().len(),
            n,
            "{outline:#}"
        );
        let bodies = mcp.ok(
            "x",
            "read_container",
            json!({ "path": "pkg0/m0.mock", "bodies": true, "ref": r }),
        );
        assert_eq!(
            bodies["external_imports"].as_array().unwrap().len(),
            n,
            "{bodies:#}"
        );
        assert!(bodies["files"]["pkg0/m0.mock"].is_string(), "{bodies:#}");
    }

    // callers: path + exact edge kinds + coverage (unresolved edge naming the target).
    let callers = mcp.ok("x", "callers", json!({ "symbol_id": "s0_1" }));
    let c = &callers["callers"][0];
    assert_eq!(c["symbol_id"], "s1_0");
    assert_eq!(c["path"], "pkg0/m1.mock");
    assert_eq!(c["edge_kinds"], json!(["Calls"]));
    assert_eq!(
        callers["coverage"]["unresolved_edges_in_snapshot"], 1,
        "{callers:#}"
    );
    assert_eq!(
        callers["coverage"]["unresolved_matching_target_name"], 1,
        "{callers:#}"
    );
    assert_eq!(callers["coverage"]["status"], "incomplete");
    let full = mcp.ok(
        "x",
        "callers",
        json!({ "symbol_id": "s2_1", "ref": root_commit }),
    );
    assert_eq!(full["coverage"]["status"], "static_complete", "{full:#}");

    // Import-wipe guard: `external_imports: []` on a non-empty list needs confirm_clear.
    let tx = mcp.begin("x");
    let e = mcp.err(
        "x",
        "update_container_imports",
        json!({ "tx_id": tx, "container_id": "c0", "external_imports": [] }),
    );
    assert!(e.contains("confirm_clear") && e.contains("add"), "{e}");
    let r = mcp.ok(
        "x",
        "update_container_imports",
        json!({ "tx_id": tx, "container_id": "c0", "remove": ["import other from \"other\""] }),
    );
    assert_eq!(r["external_imports"].as_array().unwrap().len(), 2, "{r:#}");
    let r = mcp.ok(
        "x",
        "update_container_imports",
        json!({ "tx_id": tx, "container_id": "c0", "external_imports": [], "confirm_clear": true }),
    );
    assert_eq!(r["external_imports"], json!([]));
    mcp.ok("x", "abort", json!({ "tx_id": tx }));

    // A commit SHA is a read-only ref: begin_tx refuses it.
    assert!(!mcp.call("x", "begin_tx", json!({ "ref": root_commit })).0);

    // Forced operator agent id (--agent-id / SACE_AGENT_ID) beats clientInfo; begin_tx(agent_id) still wins.
    mcp.server = SgpServer::new(3, 64).with_agent_id("ci-runner");
    mcp.server.handle_jsonrpc(
        &mut *mcp.store,
        &ad,
        "sess-9",
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "ignored-client" } } }),
    );
    let tx = mcp.begin("sess-9");
    mcp.ok("sess-9", "rename_symbol", json!({ "tx_id": tx, "symbol_id": "s2_1", "new_name": "ciName", "update_references": false }));
    assert_eq!(
        mcp.ok("sess-9", "commit", json!({ "tx_id": tx }))["agent_id"],
        "ci-runner"
    );
    let tx = mcp.ok("sess-9", "begin_tx", json!({ "agent_id": "explicit" }))["tx_id"]
        .as_u64()
        .unwrap();
    mcp.ok("sess-9", "rename_symbol", json!({ "tx_id": tx, "symbol_id": "s2_1", "new_name": "ciName2", "update_references": false }));
    assert_eq!(
        mcp.ok("sess-9", "commit", json!({ "tx_id": tx }))["agent_id"],
        "explicit"
    );
    // Session without initialize keeps the old session-id authorship.
    let mut plain = Mcp::new(
        Box::new(MemoryStore::init_with_root(mock_monorepo(1, 1), "main").0),
        &ad,
        None,
    );
    let tx = plain.begin("agent-x");
    plain.ok(
        "agent-x",
        "rename_symbol",
        json!({ "tx_id": tx, "symbol_id": "s0_0", "new_name": "y", "update_references": false }),
    );
    assert_eq!(
        plain.ok("agent-x", "commit", json!({ "tx_id": tx }))["agent_id"],
        "agent-x"
    );

    // tools/list advertises the new parameters.
    let schemas = SgpServer::tool_schemas();
    let text = schemas.to_string();
    for needle in [
        "update_references",
        "\"mode\"",
        "path_prefix",
        "confirm_clear",
        "\"agent_id\"",
        "\"projection\"",
    ] {
        assert!(text.contains(needle), "tool_schemas lacks {needle}");
    }
    drop(mcp);
    let _ = fs::remove_dir_all(&tmp);
}

/// [`MockAdapter`] recording the largest snapshot (in containers) any closure-scoped adapter call
/// receives, proving the engine never hands an adapter the whole repository.
struct CountingAdapter {
    inner: MockAdapter,
    max_containers: std::sync::atomic::AtomicUsize,
    calls: std::sync::atomic::AtomicUsize,
}

impl CountingAdapter {
    fn new() -> Self {
        Self {
            inner: MockAdapter::sound(),
            max_containers: std::sync::atomic::AtomicUsize::new(0),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn see(&self, snapshot: &Snapshot) {
        use std::sync::atomic::Ordering::SeqCst;
        self.max_containers
            .fetch_max(snapshot.containers.len(), SeqCst);
        self.calls.fetch_add(1, SeqCst);
    }

    /// Largest snapshot seen since the last call, and how many adapter calls saw one.
    fn take(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering::SeqCst;
        (
            self.max_containers.swap(0, SeqCst),
            self.calls.swap(0, SeqCst),
        )
    }
}

impl LanguageAdapter for CountingAdapter {
    fn language(&self) -> &str {
        self.inner.language()
    }

    fn soundness_mode(&self) -> sace_engine::SoundnessMode {
        self.inner.soundness_mode()
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<String, SymbolVersion>,
    ) -> BTreeMap<String, SymbolVersion> {
        self.see(snapshot);
        self.inner.compute_derived_writes(snapshot, writes)
    }

    fn classify_compat(
        &self,
        old: &sace_model::Contract,
        new: &sace_model::Contract,
    ) -> sace_engine::CompatClass {
        self.inner.classify_compat(old, new)
    }

    fn impacted(&self, snapshot: &Snapshot, target: &String) -> std::collections::BTreeSet<String> {
        self.see(snapshot);
        self.inner.impacted(snapshot, target)
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &std::collections::BTreeSet<String>,
    ) -> Result<(), Vec<sace_model::Diagnostic>> {
        self.see(overlay_snapshot);
        self.inner.validate_scoped(overlay_snapshot, to_check)
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &String,
    ) -> Result<sace_model::ProjectedContainer, String> {
        self.inner.project_container(snapshot, container_id)
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<
        (
            std::collections::BTreeSet<DependencyEdge>,
            sace_model::Contract,
        ),
        String,
    > {
        self.see(overlay_snapshot);
        self.inner.analyze_symbol(overlay_snapshot, symbol)
    }
}

/// Item 1 (field trial: `write_symbol` ~3 s vs `commit` 170 ms on a 39k-file DB): on a
/// 5,000-container / 10,000-symbol `SQLite` DB (far past the snapshot-cache bound), a warm
/// `write_symbol` + `commit`, a write on a STALE base, `rebase_tx` and the rebased `commit` all
/// hand the adapter only the dependency closure (2 containers here), never the repository,
/// and an empty `commit` is refused with `HEAD` unchanged.
#[test]
fn write_commit_and_rebase_load_only_the_closure_on_a_5000_container_sqlite_db() {
    const CONTAINERS: usize = 5_000;
    let ad = CountingAdapter::new();
    let mut store = SqliteStore::open_in_memory(32).unwrap();
    store
        .ensure_root(mock_monorepo(CONTAINERS, 2), "main")
        .unwrap();
    let mut mcp = Mcp::new(Box::new(store), &ad, None);
    // `s{c}_0` of an odd container calls `s{c-1}_1`: a 2-container closure.
    let body = |c: usize, note: &str| {
        let mut b = MockBody::default();
        b.expected_contracts
            .insert(format!("s{}_1", c - 1), "1.0".into());
        b.locals.insert(note.to_string());
        b.encode()
    };
    let closure_bound = 8;

    let stale = mcp.begin("a");
    let tx = mcp.begin("b");
    let t = bench_timer();
    let w = mcp.ok(
        "b",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "s2501_0", "body": body(2501, "b1") }),
    );
    assert_eq!(w["advisory_diagnostics"], json!([]), "{w:#}");
    let write_ms = ms_since(t);
    let (max_w, calls_w) = ad.take();
    let t = bench_timer();
    let c1 = mcp.ok(
        "b",
        "commit",
        json!({ "tx_id": tx, "message": "edit s2501_0" }),
    );
    let commit_ms = ms_since(t);
    let (max_c, _) = ad.take();
    assert!(
        calls_w > 0,
        "write_symbol must validate through the adapter"
    );
    assert!(
        max_w <= closure_bound && max_c <= closure_bound,
        "write_symbol / commit handed the adapter {max_w} / {max_c} of {CONTAINERS} containers"
    );
    assert_eq!(c1["message"], "edit s2501_0");

    // Stale base: `stale` began before c1 landed.
    let t = bench_timer();
    mcp.ok(
        "a",
        "write_symbol",
        json!({ "tx_id": stale, "symbol_id": "s4001_0", "body": body(4001, "a1") }),
    );
    let stale_write_ms = ms_since(t);
    let t = bench_timer();
    let r = mcp.ok("a", "rebase_tx", json!({ "tx_id": stale }));
    let rebase_ms = ms_since(t);
    let (max_r, calls_r) = ad.take();
    assert_eq!(r["new_base_commit"], c1["commit_id"], "{r:#}");
    assert_eq!(r["conflicting_symbols"], json!([]), "{r:#}");
    assert_eq!(r["advisory_diagnostics"], json!([]), "{r:#}");
    assert!(
        calls_r > 0,
        "rebase_tx must re-validate through the adapter"
    );
    assert!(
        max_r <= closure_bound,
        "stale write / rebase_tx handed the adapter {max_r} of {CONTAINERS} containers"
    );
    let t = bench_timer();
    let c2 = mcp.ok("a", "commit", json!({ "tx_id": stale }));
    let rebased_commit_ms = ms_since(t);
    let (max_c2, _) = ad.take();
    assert!(
        max_c2 <= closure_bound,
        "rebased commit saw {max_c2} containers"
    );
    assert_eq!(c2["parents"], json!([c1["commit_id"]]));
    let head = mcp.head_commit();
    assert_eq!(head.commit_id, c2["commit_id"].as_str().unwrap());
    assert_eq!(head.seq, 2);

    // Empty transaction: refused, HEAD unchanged, tx still open (abort works).
    let empty = mcp.begin("a");
    let e = mcp.err("a", "commit", json!({ "tx_id": empty }));
    assert!(e.contains("no staged changes"), "{e}");
    assert_eq!(mcp.head_commit().commit_id, head.commit_id);
    mcp.ok("a", "abort", json!({ "tx_id": empty }));

    eprintln!(
        "[closure 5k] write {write_ms:.1} ms, commit {commit_ms:.1} ms, stale write \
         {stale_write_ms:.1} ms, rebase_tx {rebase_ms:.1} ms, rebased commit \
         {rebased_commit_ms:.1} ms (max adapter view {max_w}/{max_c}/{max_r}/{max_c2} of \
         {CONTAINERS} containers)"
    );
    // Generous wall-clock bound for debug builds on a loaded machine; the closure-size
    // assertions above are the real O(k) proof.
    for (op, ms) in [
        ("write_symbol", write_ms),
        ("commit", commit_ms),
        ("stale write_symbol", stale_write_ms),
        ("rebase_tx", rebase_ms),
        ("rebased commit", rebased_commit_ms),
    ] {
        assert!(
            ms < 5_000.0,
            "{op} took {ms:.0} ms on a {CONTAINERS}-container DB"
        );
    }
}

/// Item 9: commit `message` + injected-clock `timestamp_ms`, `log_commits` (newest first,
/// `limit`, `truncated`), `commit_info` diffs versus the first parent, unchanged legacy commit
/// ids, and `ref` resolution of recorded Git SHAs (full, unambiguous prefix, ambiguous, short).
#[test]
fn commit_history_metadata_and_git_sha_refs() {
    let ad = MockAdapter::sound();
    let mut store = SqliteStore::open_in_memory(32).unwrap();
    let root_id = store.ensure_root(mock_monorepo(4, 2), "main").unwrap();
    let clock = std::sync::Arc::new(sace_engine::SimClock::new(1_700_000_000_000));
    let mut mcp = Mcp {
        server: SgpServer::new(3, 64).with_clock(clock.clone()),
        store: Box::new(store),
        adapter: &ad,
    };
    let edit = |note: &str| {
        let mut b = MockBody::default();
        b.expected_contracts.insert("s0_1".into(), "1.0".into());
        b.locals.insert(note.to_string());
        b.encode()
    };

    let tx = mcp.begin("alice");
    mcp.ok(
        "alice",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "s1_0", "body": edit("one") }),
    );
    let c1 = mcp.ok(
        "alice",
        "commit",
        json!({ "tx_id": tx, "message": "first edit" }),
    );
    clock.advance(1_000);
    let tx = mcp.begin("bob");
    mcp.ok(
        "bob",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "s1_0", "body": edit("two") }),
    );
    let c2 = mcp.ok("bob", "commit", json!({ "tx_id": tx }));
    assert_eq!(c1["timestamp_ms"], 1_700_000_000_000_u64);
    assert_eq!(c2["timestamp_ms"], 1_700_000_001_000_u64);
    assert!(
        c2.get("message").is_none(),
        "no message, none stored: {c2:#}"
    );

    let log = mcp.ok("s", "log_commits", json!({}));
    let entries = log["commits"].as_array().unwrap();
    let seqs: Vec<u64> = entries.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, [2, 1, 0], "{log:#}");
    assert_eq!(entries[0]["agent_id"], "bob");
    assert_eq!(entries[1]["agent_id"], "alice");
    assert_eq!(entries[1]["message"], "first edit");
    assert_eq!(entries[2]["commit_id"], root_id.as_str());
    assert_eq!(log["truncated"], false);
    let short = mcp.ok("s", "log_commits", json!({ "limit": 2 }));
    assert_eq!(short["commits"].as_array().unwrap().len(), 2);
    assert_eq!(short["truncated"], true);

    let info = mcp.ok("s", "commit_info", json!({ "commit_id": c1["commit_id"] }));
    assert_eq!(info["message"], "first edit");
    assert_eq!(info["diff"]["base"], root_id.as_str());
    assert_eq!(info["diff"]["symbols"]["modified"]["ids"], json!(["s1_0"]));
    assert_eq!(info["diff"]["symbols"]["added"]["count"], 0);
    assert_eq!(info["diff"]["symbols"]["deleted"]["count"], 0);
    let root = mcp.ok("s", "commit_info", json!({ "commit_id": root_id }));
    assert_eq!(root["diff"]["root"], true);
    assert_eq!(root["diff"]["containers_added"], 4);

    // `message` / `timestamp_ms` are part of the id only when present.
    let plain = sace_model::Commit::new(
        vec![],
        "snap".into(),
        "a",
        1,
        std::collections::BTreeSet::new(),
    );
    assert_eq!(
        plain.clone().with_meta(None, None).commit_id,
        plain.commit_id
    );
    assert_ne!(
        plain.clone().with_meta(Some("m".into()), None).commit_id,
        plain.commit_id
    );

    // Git SHA refs.
    let c1_id = c1["commit_id"].as_str().unwrap().to_string();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    mcp.store.record_git_sha(sha, &c1_id).unwrap();
    for r in [sha, "0123456789ab", "0123456"] {
        let h = mcp.ok("s", "head", json!({ "ref": r }));
        assert_eq!(h["commit_id"], c1_id.as_str(), "ref {r}: {h:#}");
        assert_eq!(h["resolved_from"], "git_sha");
    }
    let rc = mcp.ok(
        "s",
        "read_container",
        json!({ "container_id": "c1", "ref": "0123456789ab" }),
    );
    assert_eq!(rc["container_id"], "c1", "{rc:#}");
    mcp.store
        .record_git_sha("0123456fffffffffffffffffffffffffffffffff", &root_id)
        .unwrap();
    let e = mcp.err("s", "head", json!({ "ref": "0123456" }));
    assert!(e.contains("ambiguous"), "{e}");
    let h = mcp.ok("s", "head", json!({ "ref": "01234567" }));
    assert_eq!(h["commit_id"], c1_id.as_str());
    let e = mcp.err("s", "head", json!({ "ref": "012345" }));
    assert!(
        e.contains("not found"),
        "too-short prefix is not a git ref: {e}"
    );
}

/// Item 7: synthetic `__stmt_N` statement pseudo-symbols never pollute `semantic` / `hybrid`
/// results (field trial: `__stmt_1` ranked #2 for "query gate cargo"), on both the `SQLite` FTS5
/// path and the in-memory BM25 reference; `exact` mode and an explicit `__stmt` query still
/// find them.
#[test]
fn semantic_search_hides_stmt_pseudo_symbols_unless_asked() {
    let mut syms = BTreeMap::new();
    let mut ctrs: BTreeMap<String, Container> = BTreeMap::new();
    let mut add = |cid: &str, path: &str, sv: SymbolVersion| {
        ctrs.entry(cid.to_string())
            .or_insert_with(|| Container::new(cid, "mock", "module", path, false))
            .members
            .push(sv.symbol_id.clone());
        syms.insert(sv.symbol_id.clone(), sv);
    };
    let gate = "tools/query_gate_cargo.py";
    add(
        "g",
        gate,
        sym("g_runner", "GateCargoRunner", "g", "class", "", 0),
    );
    add(
        "g",
        gate,
        sym("g_stmt0", "__stmt_0", "g", "statement", "", 1),
    );
    add(
        "g",
        gate,
        sym("g_stmt1", "__stmt_1", "g", "statement", "", 2),
    );
    for i in 0..40 {
        let cid = format!("f{i}");
        let path = format!("tools/other{i}.py");
        add(
            &cid,
            &path,
            sym(
                &format!("f_{i}"),
                &format!("helper{i}"),
                &cid,
                "function",
                "",
                0,
            ),
        );
    }
    for c in ctrs.values_mut() {
        c.rehash();
    }
    let corpus = Snapshot::from_maps(syms, ctrs);
    let ad = MockAdapter::sound();
    let mut sqlite = SqliteStore::open_in_memory(4).unwrap();
    sqlite.ensure_root(corpus.clone(), "main").unwrap();
    let stores: Vec<Box<dyn ObjectStore>> = vec![
        Box::new(sqlite),
        Box::new(MemoryStore::init_with_root(corpus, "main").0),
    ];
    for store in stores {
        let mut mcp = Mcp::new(store, &ad, None);
        for mode in ["semantic", "hybrid"] {
            let r = mcp.ok(
                "s",
                "search_symbols",
                json!({ "query": "query gate cargo", "mode": mode }),
            );
            let n = names(&r);
            assert_eq!(
                n.first().map(String::as_str),
                Some("GateCargoRunner"),
                "{mode}: {n:?}"
            );
            assert!(!n.iter().any(|x| x.starts_with("__stmt_")), "{mode}: {n:?}");
        }
        let asked = mcp.ok(
            "s",
            "search_symbols",
            json!({ "query": "__stmt gate cargo", "mode": "semantic" }),
        );
        assert!(
            names(&asked).iter().any(|x| x.starts_with("__stmt_")),
            "{asked:#}"
        );
        let exact = mcp.ok("s", "search_symbols", json!({ "query": "__stmt_1" }));
        assert_eq!(names(&exact), ["__stmt_1"]);
    }
}

#[test]
fn sparse_overlay_build_outputs_never_reach_repo_root() {
    // Dogfooding regression: the overlay symlinked `adapters/ts/dist` / `adapters/rs/target`
    // straight into repo_root, so `tsc` / `cargo build` inside run_tests wrote build artifacts
    // into the REAL repository. Build-output dirs of touched dirs (the edited package AND the
    // repo root) must be omitted (recreated fresh in the sandbox), never linked, and every
    // command (also `sh -c "cargo ..."`) must build into an isolated CARGO_TARGET_DIR.
    let ad = MockAdapter::sound();
    let tmp = unique_tmp("sparse_build_outputs");
    let repo = tmp.join("repo");
    let root = mock_monorepo(300, 2);
    sace_git::export_full(&ad, &root, &repo, true).unwrap();
    write_files(
        &repo,
        &[
            ("pkg0/package.json", "{}\n"),
            ("pkg1/package.json", "{}\n"),
            ("pkg2/package.json", "{}\n"),
            // Stale build outputs of the EDITED package, plus its read-only deps.
            ("pkg1/dist/old.js", "stale\n"),
            ("pkg1/target/old.bin", "stale\n"),
            ("pkg1/coverage/lcov.info", "stale\n"),
            ("pkg1/.next/cache.txt", "stale\n"),
            ("pkg1/node_modules/dep/index.js", "module.exports = 1;\n"),
            // Root-level build output (repo_root has NO `target/`: it must never be created).
            ("dist/root.js", "stale\n"),
            ("shared_build/keep.txt", "keep\n"),
        ],
    );
    // A build-output dir that is itself a symlink out of the package.
    crate::symlink("../shared_build", repo.join("pkg1/build"));
    let digest0 = small_tree(&repo);
    let repo_str = repo.to_string_lossy().to_string();

    let mut store = SqliteStore::open(tmp.join("b.sace.db"), 4).unwrap();
    store.ensure_root(root, "main").unwrap();
    let mut mcp = Mcp::new(Box::new(store), &ad, Some(&repo));
    let script = format!(
        "set -e; \
         for d in pkg1/dist pkg1/target pkg1/coverage pkg1/.next pkg1/build dist target; do test ! -e \"$d\"; done; \
         test -L pkg1/node_modules; test -f pkg1/node_modules/dep/index.js; test -L shared_build; \
         grep -q ' 1.7' pkg1/m150.mock; \
         mkdir -p pkg1/dist pkg1/target pkg1/build dist target; \
         echo built > pkg1/dist/out.js; echo built > pkg1/target/out.bin; echo built > pkg1/build/out.js; \
         echo built > dist/out.js; echo built > target/out.bin; \
         test -n \"$CARGO_TARGET_DIR\"; case \"$CARGO_TARGET_DIR\" in \"{repo_str}\"*) exit 7;; esac; \
         echo ISOLATED_OK"
    );
    let tx = mcp.begin("agent");
    let body = mcp.head().symbols["s150_1"].body.clone();
    mcp.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "s150_1", "body": body, "contract_surface": "1.7" }),
    );
    let mut workspaces: Vec<String> = Vec::new();
    for (label, params) in [
        ("staged auto", json!({ "tx_id": tx })),
        (
            "staged delta",
            json!({ "tx_id": tx, "projection": "delta" }),
        ),
        ("committed", json!({})),
    ] {
        if label == "committed" {
            mcp.ok("agent", "commit", json!({ "tx_id": tx }));
        }
        let mut params = params;
        params["command"] = json!("sh");
        params["args"] = json!(["-c", script]);
        let r = mcp.ok("agent", "run_tests", params);
        workspaces.push(r["workspace"].as_str().unwrap().to_string());
        assert_eq!(r["passed"], true, "{label}: {r:#}");
        assert!(
            r["stdout"].as_str().unwrap().contains("ISOLATED_OK"),
            "{label}: {r:#}"
        );
        // pkg1/{dist,target,coverage,.next,build->} + root dist: omitted, never linked.
        assert_eq!(r["isolated_build_dirs"], 6, "{label}: {r:#}");
        for p in [
            "target",
            "dist/out.js",
            "pkg1/dist/out.js",
            "pkg1/target/out.bin",
            "shared_build/out.js",
        ] {
            assert!(
                !repo.join(p).exists(),
                "{label}: run_tests wrote {p} into repo_root"
            );
        }
        assert_eq!(small_tree(&repo), digest0, "{label}: repo_root was mutated");
    }
    for ws in &workspaces {
        assert!(!Path::new(ws).exists(), "leaked scratch dir {ws}");
    }
    drop(mcp);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn tx_id_reads_see_own_staged_writes_creates_deletes_and_imports_while_main_is_unchanged() {
    let ad = MockAdapter::sound();
    let mut sqlite = SqliteStore::open_in_memory(4).unwrap();
    sqlite.ensure_root(ergonomics_root(), "main").unwrap();
    let stores: Vec<Box<dyn ObjectStore>> = vec![
        Box::new(sqlite),
        Box::new(MemoryStore::init_with_root(ergonomics_root(), "main").0),
    ];
    let outline_ids = |r: &Value, key: &str| -> Vec<String> {
        r[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["symbol_id"].as_str().unwrap().to_string())
            .collect()
    };
    let staged_import = "import staged from \"staged\"";
    for store in stores {
        let mut mcp = Mcp::new(store, &ad, None);
        let main_c0 = mcp.ok(
            "a",
            "read_container",
            json!({ "container_id": "c0", "bodies": true }),
        );
        let tx = mcp.begin("a");
        let mut edited = MockBody::default();
        edited.locals.insert("staged_local".into());
        mcp.ok("a", "write_symbol", json!({ "tx_id": tx, "symbol_id": "s0_0", "body": edited.encode(), "contract_surface": "2.0" }));
        mcp.ok("a", "create_symbol", json!({ "tx_id": tx, "container_id": "c0", "symbol_id": "s0_new", "body": MockBody::default().encode(), "display_name": "stagedFresh", "kind": "function" }));
        mcp.ok(
            "a",
            "delete_symbol",
            json!({ "tx_id": tx, "symbol_id": "s2_1" }),
        );
        mcp.ok(
            "a",
            "delete_symbol",
            json!({ "tx_id": tx, "symbol_id": "s1_0" }),
        );
        mcp.ok(
            "a",
            "update_container_imports",
            json!({ "tx_id": tx, "container_id": "c0", "add": [staged_import] }),
        );
        mcp.ok("a", "create_container", json!({ "tx_id": tx, "path": "pkg9/fresh.mock", "container_id": "cfresh", "external_imports": ["import fresh"] }));
        mcp.ok("a", "create_symbol", json!({ "tx_id": tx, "container_id": "cfresh", "symbol_id": "s_fresh", "body": MockBody::default().encode(), "display_name": "freshFn", "kind": "function" }));

        // read_symbol(tx_id): staged body / contract / imports / outline.
        let rs = mcp.ok(
            "a",
            "read_symbol",
            json!({ "symbol_id": "s0_0", "tx_id": tx, "include_outline": true, "include_imports": true }),
        );
        assert_eq!(rs["staged"], true, "{rs:#}");
        assert_eq!(rs["tx_id"], tx);
        assert_eq!(rs["symbol"]["body"], edited.encode());
        assert_eq!(rs["symbol"]["contract"]["surface"], "2.0");
        assert_eq!(rs["path"], "pkg0/m0.mock");
        assert!(
            rs["container_imports"]
                .as_array()
                .unwrap()
                .contains(&json!(staged_import)),
            "{rs:#}"
        );
        assert_eq!(rs["container_staged"], true);
        assert_eq!(
            outline_ids(&rs, "container_outline"),
            ["s0_1", "s0_new"],
            "{rs:#}"
        );
        let fresh = mcp.ok(
            "a",
            "read_symbol",
            json!({ "symbol_id": "s0_new", "tx_id": tx }),
        );
        assert_eq!(
            (
                fresh["staged"].clone(),
                fresh["symbol"]["display_name"].clone()
            ),
            (json!(true), json!("stagedFresh"))
        );
        assert!(fresh["source_line"].as_u64().is_some(), "{fresh:#}");
        let untouched = mcp.ok(
            "a",
            "read_symbol",
            json!({ "symbol_id": "s0_1", "tx_id": tx }),
        );
        assert_eq!(untouched["staged"], false, "{untouched:#}");
        let gone = mcp.err(
            "a",
            "read_symbol",
            json!({ "symbol_id": "s2_1", "tx_id": tx }),
        );
        assert!(gone.contains("not found"), "{gone}");
        let in_new = mcp.ok(
            "a",
            "read_symbol",
            json!({ "symbol_id": "s_fresh", "tx_id": tx, "include_imports": true }),
        );
        assert_eq!(
            (in_new["path"].clone(), in_new["container_imports"].clone()),
            (json!("pkg9/fresh.mock"), json!(["import fresh"]))
        );

        // read_container(tx_id): outline + projected bodies.
        let rc = mcp.ok(
            "a",
            "read_container",
            json!({ "container_id": "c0", "tx_id": tx }),
        );
        assert_eq!(
            outline_ids(&rc, "outline"),
            ["s0_0", "s0_1", "s0_new"],
            "{rc:#}"
        );
        assert_eq!(
            (rc["staged"].clone(), rc["container_staged"].clone()),
            (json!(true), json!(true))
        );
        assert_eq!(
            rc["external_imports"].as_array().unwrap().len(),
            3,
            "{rc:#}"
        );
        let rcb = mcp.ok(
            "a",
            "read_container",
            json!({ "path": "pkg0/m0.mock", "tx_id": tx, "bodies": true }),
        );
        let text = rcb["files"]["pkg0/m0.mock"].as_str().unwrap();
        assert!(
            text.contains("stagedFresh") && text.contains("s0_0 (value:fn0x0) 2.0"),
            "{text}"
        );
        let rc2 = mcp.ok(
            "a",
            "read_container",
            json!({ "container_id": "c2", "tx_id": tx }),
        );
        assert_eq!(outline_ids(&rc2, "outline"), ["s2_0"], "{rc2:#}");
        assert_eq!(rc2["deleted_in_tx"], json!(["s2_1"]));
        let created = mcp.ok(
            "a",
            "read_container",
            json!({ "path": "pkg9/fresh.mock", "tx_id": tx }),
        );
        assert_eq!(
            (
                created["created_in_tx"].clone(),
                created["container_id"].clone()
            ),
            (json!(true), json!("cfresh")),
            "{created:#}"
        );
        assert_eq!(outline_ids(&created, "outline"), ["s_fresh"]);

        // callers(tx_id): the staged deletion of the only caller hides it.
        let main_callers = mcp.ok("a", "callers", json!({ "symbol_id": "s0_1" }));
        assert_eq!(
            outline_ids(&main_callers, "callers"),
            ["s1_0"],
            "{main_callers:#}"
        );
        let tx_callers = mcp.ok("a", "callers", json!({ "symbol_id": "s0_1", "tx_id": tx }));
        assert_eq!(
            outline_ids(&tx_callers, "callers"),
            Vec::<String>::new(),
            "{tx_callers:#}"
        );

        // `main` (no tx_id) never sees uncommitted writes.
        let main_rs = mcp.ok(
            "a",
            "read_symbol",
            json!({ "symbol_id": "s0_0", "include_outline": true, "include_imports": true }),
        );
        assert_eq!(main_rs["symbol"]["contract"]["surface"], "1.0");
        assert!(main_rs.get("staged").is_none());
        assert_eq!(main_rs["container_imports"].as_array().unwrap().len(), 2);
        assert_eq!(outline_ids(&main_rs, "container_outline"), ["s0_1"]);
        assert!(
            mcp.err("a", "read_symbol", json!({ "symbol_id": "s0_new" }))
                .contains("not found")
        );
        mcp.ok("a", "read_symbol", json!({ "symbol_id": "s2_1" }));
        assert!(
            mcp.err("a", "read_container", json!({ "path": "pkg9/fresh.mock" }))
                .contains("no container owns path")
        );
        assert_eq!(
            mcp.ok(
                "a",
                "read_container",
                json!({ "container_id": "c0", "bodies": true })
            ),
            main_c0
        );

        // tx_id is exclusive with ref; unknown tx ids are refused.
        let both = mcp.err(
            "a",
            "read_symbol",
            json!({ "symbol_id": "s0_0", "tx_id": tx, "ref": "main" }),
        );
        assert!(both.contains("mutually exclusive"), "{both}");
        assert!(
            mcp.err(
                "a",
                "read_container",
                json!({ "container_id": "c0", "tx_id": 9999 })
            )
            .contains("tx not found")
        );

        // A container deleted in the tx reads as not found (its members too); main still has it.
        let tx2 = mcp.begin("b");
        mcp.ok(
            "b",
            "delete_container",
            json!({ "tx_id": tx2, "container_id": "c2", "cascade_symbols": true }),
        );
        assert!(
            mcp.err(
                "b",
                "read_container",
                json!({ "container_id": "c2", "tx_id": tx2 })
            )
            .contains("not found")
        );
        assert!(
            mcp.err(
                "b",
                "read_symbol",
                json!({ "symbol_id": "s2_0", "tx_id": tx2 })
            )
            .contains("not found")
        );
        mcp.ok("b", "read_container", json!({ "container_id": "c2" }));
        mcp.ok("b", "abort", json!({ "tx_id": tx2 }));

        // After commit, main reflects what the tx read showed.
        mcp.ok("a", "commit", json!({ "tx_id": tx }));
        let after = mcp.ok("a", "read_container", json!({ "container_id": "c0" }));
        assert_eq!(outline_ids(&after, "outline"), ["s0_0", "s0_1", "s0_new"]);
    }
}

/// Tx survival on a failed commit: stage 2 symbols (1 valid, 1 with a type error) -> `commit`
/// is rejected with `tx_alive: true` and HEAD unchanged -> a peer commit lands, the agent
/// `rebase_tx`es (after a GC sweep) and fixes ONLY the broken symbol in the SAME `tx_id` ->
/// the retry lands BOTH symbols. Only success or `abort` closes the tx. Runs on the full
/// snapshot (`MemoryStore`) and the O(k) delta (`SqliteStore`) commit paths.
#[test]
fn rejected_commit_keeps_tx_alive_for_fix_and_retry() {
    let ad = MockAdapter::sound();
    // A call of `s0_1` (contract "1.0") expecting `surface`: a major mismatch is a type error.
    let body = |surface: &str, note: &str| {
        let mut b = MockBody::default();
        b.expected_contracts.insert("s0_1".into(), surface.into());
        b.locals.insert(note.to_string());
        b.encode()
    };
    let mut sqlite = SqliteStore::open_in_memory(32).unwrap();
    sqlite.ensure_root(mock_monorepo(4, 2), "main").unwrap();
    let stores: [(&str, Box<dyn ObjectStore>); 2] = [
        (
            "memory",
            Box::new(MemoryStore::init_with_root(mock_monorepo(4, 2), "main").0),
        ),
        ("sqlite", Box::new(sqlite)),
    ];
    for (kind, store) in stores {
        let mut mcp = Mcp {
            server: SgpServer::new(3, 64),
            store,
            adapter: &ad,
        };
        let root = mcp.head_commit().commit_id;
        let tx = mcp.begin("alice");
        mcp.ok(
            "alice",
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": "s1_0", "body": body("1.0", "valid") }),
        );
        mcp.ok(
            "alice",
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": "s3_0", "body": body("9.0", "broken") }),
        );

        // Rejected twice in a row: HEAD unchanged, the tx and BOTH staged writes survive.
        for attempt in 0..2 {
            let (ok, r) = mcp.call("alice", "commit", json!({ "tx_id": tx }));
            assert!(!ok, "{kind} #{attempt}: type error must reject: {r:#}");
            assert_eq!(r["tx_alive"], true, "{kind} #{attempt}: {r:#}");
            assert_eq!(r["tx_id"], tx, "{kind} #{attempt}: {r:#}");
            let diags = r["diagnostics"].as_array().unwrap();
            assert!(
                !diags.is_empty() && diags.iter().all(|d| d["symbol_id"] == "s3_0"),
                "{kind} #{attempt}: only the broken symbol is blamed: {r:#}"
            );
            assert_eq!(mcp.head_commit().commit_id, root, "{kind}: HEAD moved");
        }
        let gc = mcp.ok("s", "gc_sweep", json!({}));
        assert_eq!(gc["active_txs"], 1, "{kind}: {gc:#}");
        assert_eq!(gc["staged_writes"], 2, "{kind}: {gc:#}");

        // A peer lands meanwhile; the surviving tx rebases onto it without re-staging.
        let peer = mcp.begin("bob");
        mcp.ok(
            "bob",
            "write_symbol",
            json!({ "tx_id": peer, "symbol_id": "s2_0", "body": body("1.0", "peer") }),
        );
        mcp.ok("bob", "commit", json!({ "tx_id": peer }));
        let rb = mcp.ok("alice", "rebase_tx", json!({ "tx_id": tx }));
        assert_eq!(rb["conflicting_symbols"], json!([]), "{kind}: {rb:#}");

        // Fix ONLY the broken symbol in the SAME tx and retry.
        mcp.ok(
            "alice",
            "replace_in_symbol",
            json!({ "tx_id": tx, "symbol_id": "s3_0", "old": "\"9.0\"", "new": "\"1.0\"" }),
        );
        let c = mcp.ok(
            "alice",
            "commit",
            json!({ "tx_id": tx, "message": "fixed" }),
        );
        assert_eq!(c["agent_id"], "alice", "{kind}: {c:#}");
        let head = mcp.head();
        assert_eq!(head.symbols["s1_0"].body, body("1.0", "valid"), "{kind}");
        assert_eq!(head.symbols["s3_0"].body, body("1.0", "broken"), "{kind}");
        assert_eq!(head.symbols["s2_0"].body, body("1.0", "peer"), "{kind}");
        assert_eq!(mcp.head_commit().seq, 2, "{kind}");

        // Success closes the tx: a re-commit reports it gone.
        let (ok, r) = mcp.call("alice", "commit", json!({ "tx_id": tx }));
        assert!(!ok && r["tx_alive"] == false, "{kind}: {r:#}");

        // So does an explicit `abort` after a rejection (releasing its pin).
        let tx2 = mcp.begin("alice");
        mcp.ok(
            "alice",
            "write_symbol",
            json!({ "tx_id": tx2, "symbol_id": "s1_0", "body": body("9.0", "again") }),
        );
        let (ok, r) = mcp.call("alice", "commit", json!({ "tx_id": tx2 }));
        assert!(!ok && r["tx_alive"] == true, "{kind}: {r:#}");
        mcp.ok("alice", "abort", json!({ "tx_id": tx2 }));
        let (ok, r) = mcp.call("alice", "commit", json!({ "tx_id": tx2 }));
        assert!(!ok && r["tx_alive"] == false, "{kind}: {r:#}");
        assert_eq!(
            mcp.ok("s", "gc_sweep", json!({}))["active_txs"],
            0,
            "{kind}"
        );
    }
}

/// Issue #7 prototype branches over BOTH stores: fork `proto/experiment` from `main`, commit on
/// it while `main` stays put, `run_tests(ref)` it, merge it back with `merge_branches`; throw
/// away `proto/discard` (refused while a tx is open on it) and prove `gc_sweep` reclaims its
/// snapshot while live heads survive; plus every refusal (`main`, duplicates, bad names).
#[test]
fn prototype_branches_create_commit_test_merge_delete_and_gc() {
    /// Contract surface of `sid` at `git_ref`.
    fn surface(mcp: &mut Mcp<'_>, git_ref: &str, sid: &str) -> Value {
        mcp.ok(
            "x",
            "read_symbol",
            json!({ "symbol_id": sid, "ref": git_ref }),
        )["symbol"]["contract"]["surface"]
            .clone()
    }

    let ad = MockAdapter::sound();
    let tmp = unique_tmp("proto_branches");
    let repo = tmp.join("repo");
    let root = mock_monorepo(3, 2);
    sace_git::export_full(&ad, &root, &repo, true).unwrap();
    let mut sqlite = SqliteStore::open(tmp.join("branches.sace.db"), 4).unwrap();
    sqlite.ensure_root(root.clone(), "main").unwrap();
    let stores: Vec<(&str, Box<dyn ObjectStore>)> = vec![
        ("sqlite", Box::new(sqlite)),
        (
            "memory",
            Box::new(MemoryStore::init_with_root(root, "main").0),
        ),
    ];
    for (label, store) in stores {
        let mut mcp = Mcp::new(store, &ad, Some(&repo));
        let main0 = mcp.head_commit();

        // Fork proto/experiment from main (from_ref defaults to main).
        let b = mcp.ok("a", "create_branch", json!({ "name": "proto/experiment" }));
        assert_eq!(
            (b["name"].clone(), b["from_ref"].clone()),
            (json!("proto/experiment"), json!("main")),
            "{label}: {b:#}"
        );
        assert_eq!(b["commit_id"], json!(&main0.commit_id), "{label}");
        assert_eq!(b["snapshot_id"], json!(&main0.snapshot_id), "{label}");

        // Commit on the branch: main does not move.
        let tx = mcp.ok("a", "begin_tx", json!({ "ref": "proto/experiment" }))["tx_id"]
            .as_u64()
            .unwrap();
        let body = mcp.head().symbols["s1_1"].body.clone();
        mcp.ok(
            "a",
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": "s1_1", "body": body, "contract_surface": "1.7" }),
        );
        let exp = mcp.ok(
            "a",
            "commit",
            json!({ "tx_id": tx, "message": "experiment" }),
        );
        let exp_commit = exp["commit_id"].as_str().unwrap().to_string();
        let exp_snapshot = exp["snapshot_id"].as_str().unwrap().to_string();
        assert_eq!(
            mcp.head_commit().commit_id,
            main0.commit_id,
            "{label}: main moved"
        );
        assert_eq!(
            mcp.ok("x", "head", json!({ "ref": "proto/experiment" }))["commit_id"],
            json!(&exp_commit),
            "{label}"
        );
        assert_eq!(
            surface(&mut mcp, "proto/experiment", "s1_1"),
            "1.7",
            "{label}"
        );
        assert_eq!(surface(&mut mcp, "main", "s1_1"), "1.0", "{label}");

        // run_tests(ref) sees the branch; main does not.
        let probe = json!(["-c", "grep -q ' 1.7' pkg0/m1.mock"]);
        let r = mcp.ok(
            "a",
            "run_tests",
            json!({ "ref": "proto/experiment", "command": "sh", "args": probe }),
        );
        assert_eq!(r["passed"], true, "{label}: {r:#}");
        let r = mcp.ok(
            "a",
            "run_tests",
            json!({ "ref": "main", "command": "sh", "args": probe }),
        );
        assert_eq!(
            r["passed"], false,
            "{label}: main must lack the experiment: {r:#}"
        );

        // list_branches: sorted, with heads.
        let lb = mcp.ok("x", "list_branches", json!({}));
        assert_eq!(
            lb["branches"],
            json!([
                { "name": "main", "commit_id": &main0.commit_id, "snapshot_id": &main0.snapshot_id },
                { "name": "proto/experiment", "commit_id": &exp_commit, "snapshot_id": &exp_snapshot },
            ]),
            "{label}"
        );

        // Refusals: main, duplicates, bad names, unknown sources / branches, missing name.
        let e = mcp.err("a", "delete_branch", json!({ "name": "main" }));
        assert!(e.contains("protected ref `main`"), "{label}: {e}");
        let e = mcp.err("a", "create_branch", json!({ "name": "proto/experiment" }));
        assert!(
            e.contains("already exists") && e.contains("conflict"),
            "{label}: {e}"
        );
        let e = mcp.err(
            "a",
            "create_branch",
            json!({ "name": "main", "from_ref": "proto/experiment" }),
        );
        assert!(e.contains("already exists"), "{label}: {e}");
        for bad in [
            "",
            "/lead",
            "trail/",
            "a..b",
            "a//b",
            "has space",
            "nul\0x",
            "tab\tx",
            "ü",
        ] {
            let e = mcp.err("a", "create_branch", json!({ "name": bad }));
            assert!(e.contains("invalid branch name"), "{label}: {bad:?}: {e}");
        }
        let e = mcp.err(
            "a",
            "create_branch",
            json!({ "name": "proto/x", "from_ref": "nope" }),
        );
        assert!(e.contains("not found"), "{label}: {e}");
        let e = mcp.err("a", "create_branch", json!({}));
        assert!(e.contains("`name` is required"), "{label}: {e}");
        let e = mcp.err("a", "delete_branch", json!({ "name": "proto/never" }));
        assert!(e.contains("branch not found"), "{label}: {e}");
        assert_eq!(
            mcp.store.get_ref("main").unwrap(),
            main0.commit_id,
            "{label}"
        );
        assert_eq!(
            mcp.store.get_ref("proto/experiment").unwrap(),
            exp_commit,
            "{label}"
        );
        assert!(mcp.store.get_ref("proto/x").is_err(), "{label}");

        // Merge the experiment into main.
        let merged = mcp.ok(
            "a",
            "merge_branches",
            json!({ "commits": [&main0.commit_id, &exp_commit], "target_ref": "main" }),
        );
        assert_ne!(merged["merged"], json!(false), "{label}: {merged:#}");
        let main1 = mcp.head_commit();
        assert_ne!(main1.commit_id, main0.commit_id, "{label}");
        assert_eq!(surface(&mut mcp, "main", "s1_1"), "1.7", "{label}");

        // Throwaway branch: commit, refuse delete while a tx is open on it, delete, GC.
        mcp.ok(
            "a",
            "create_branch",
            json!({ "name": "proto/discard", "from_ref": "main" }),
        );
        let tx = mcp.ok("a", "begin_tx", json!({ "ref": "proto/discard" }))["tx_id"]
            .as_u64()
            .unwrap();
        let body = mcp.head().symbols["s2_1"].body.clone();
        mcp.ok(
            "a",
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": "s2_1", "body": body, "contract_surface": "9.9" }),
        );
        let discard = mcp.ok(
            "a",
            "commit",
            json!({ "tx_id": tx, "message": "discard me" }),
        );
        let discard_commit = discard["commit_id"].as_str().unwrap().to_string();
        let discard_snapshot = discard["snapshot_id"].as_str().unwrap().to_string();
        assert!(mcp.store.has_snapshot(&discard_snapshot), "{label}");
        let open = mcp.ok("b", "begin_tx", json!({ "ref": "proto/discard" }))["tx_id"]
            .as_u64()
            .unwrap();
        let e = mcp.err("a", "delete_branch", json!({ "name": "proto/discard" }));
        assert!(
            e.contains("open transaction") && e.contains(&open.to_string()),
            "{label}: {e}"
        );
        mcp.ok("b", "abort", json!({ "tx_id": open }));
        let d = mcp.ok("a", "delete_branch", json!({ "name": "proto/discard" }));
        assert_eq!(
            d,
            json!({
                "deleted": "proto/discard",
                "previous_commit_id": &discard_commit,
                "previous_snapshot_id": &discard_snapshot,
            }),
            "{label}"
        );
        assert!(mcp.store.get_ref("proto/discard").is_err(), "{label}");
        let e = mcp.err("x", "head", json!({ "ref": "proto/discard" }));
        assert!(e.contains("not found"), "{label}: {e}");
        let gc = mcp.ok("a", "gc_sweep", json!({}));
        assert!(
            gc["reclaimed_snapshots"].as_u64().unwrap() >= 1,
            "{label}: {gc:#}"
        );
        assert!(
            !mcp.store.has_snapshot(&discard_snapshot),
            "{label}: deleted branch snapshot must be reclaimed"
        );
        assert!(
            mcp.store.has_snapshot(&main1.snapshot_id),
            "{label}: main head lost"
        );
        assert!(
            mcp.store.has_snapshot(&exp_snapshot),
            "{label}: live branch head lost"
        );
        assert_eq!(surface(&mut mcp, "main", "s1_1"), "1.7", "{label}");
        assert_eq!(
            surface(&mut mcp, "proto/experiment", "s1_1"),
            "1.7",
            "{label}"
        );

        // Re-creating a deleted name starts clean (no stale per-ref indexes).
        let again = mcp.ok("a", "create_branch", json!({ "name": "proto/discard" }));
        assert_eq!(again["commit_id"], json!(&main1.commit_id), "{label}");
        assert_eq!(surface(&mut mcp, "proto/discard", "s2_1"), "1.0", "{label}");
        let hits = mcp.ok(
            "x",
            "search_symbols",
            json!({ "query": "fn2x1", "ref": "proto/discard" }),
        );
        assert_eq!(names(&hits), vec!["fn2x1"], "{label}: {hits:#}");
        mcp.ok("a", "delete_branch", json!({ "name": "proto/discard" }));
        let refs: Vec<String> = mcp.store.list_refs().into_keys().collect();
        assert_eq!(refs, ["main", "proto/experiment"], "{label}");
    }
    let _ = fs::remove_dir_all(&tmp);
}

/// Issue #7: the branch-name grammar and the advertised branch tool schemas.
#[test]
fn branch_names_follow_the_safe_ref_grammar_and_tools_are_advertised() {
    use sace_sgp::branches::{BRANCH_TOOLS, MAX_BRANCH_NAME_LEN, validate_branch_name};
    for ok in ["proto/experiment", "main", "a", "v1.2-rc_3", "team/x/y"] {
        assert_eq!(validate_branch_name(ok), Ok(()), "{ok}");
    }
    let long = "x".repeat(MAX_BRANCH_NAME_LEN + 1);
    for bad in [
        "",
        "/lead",
        "trail/",
        "a..b",
        "..",
        "a//b",
        "has space",
        "tab\tx",
        "nul\0x",
        "new\nline",
        "ü",
        "a:b",
        "a~b",
        "a\\b",
        long.as_str(),
    ] {
        let err = validate_branch_name(bad).unwrap_err();
        assert!(err.starts_with("invalid branch name"), "{bad:?}: {err}");
    }
    let schemas = SgpServer::tool_schemas();
    for tool in BRANCH_TOOLS {
        let schema = schemas
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == tool)
            .unwrap_or_else(|| panic!("tools/list lacks {tool}"));
        assert!(schema["inputSchema"].is_object(), "{schema:#}");
    }
}

/// Issue #9: the read-only, lockfile-keyed external dependency index. A fixture repo with
/// `composer.lock` + `vendor/laravel/framework` and `package-lock.json` + `node_modules/@types/demo`:
/// default `search_symbols` is unchanged (no dependency hits), `include_deps: true` finds the
/// vendor `Model` and `@types/demo` symbols tagged `source: dependency`, `read_dependency` /
/// `read_symbol(dep:...)` return exact signatures and bodies, a second open is a lockfile-hash
/// cache hit while editing `composer.lock` re-keys the index, and no write tool, commit,
/// `export_git` or `gc_sweep` ever touches a dependency symbol or file.
#[test]
fn dependency_index_is_lockfile_keyed_read_only_and_isolated_from_the_repo_graph() {
    let ad = MockAdapter::sound();
    let tmp = unique_tmp("dep_index");
    let repo = tmp.join("repo");
    let cache = tmp.join("dep-cache");
    let model_php = "<?php\n\nnamespace Illuminate\\Database\\Eloquent;\n\n/**\n * Eloquent base model.\n */\nabstract class Model implements \\ArrayAccess\n{\n    /**\n     * Save the model to the database.\n     */\n    public function save(array $options = []): bool\n    {\n        return true;\n    }\n\n    private function hidden() {}\n}\n";
    let demo_dts = "/** Greets someone. */\nexport declare function greet(name: string): string;\nexport interface DemoOptions {\n    verbose?: boolean;\n}\n";
    write_files(
        &repo,
        &[
            (
                "composer.lock",
                "{\"packages\": [{\"name\": \"laravel/framework\"}]}",
            ),
            ("vendor/laravel/framework/src/Eloquent/Model.php", model_php),
            ("package-lock.json", "{\"lockfileVersion\": 3}"),
            ("node_modules/@types/demo/index.d.ts", demo_dts),
        ],
    );
    let mut store = SqliteStore::open(tmp.join("deps.sace.db"), 4).unwrap();
    store.ensure_root(mock_monorepo(2, 2), "main").unwrap();
    let server = SgpServer::new(3, 64)
        .with_repo_root(&repo)
        .with_dep_cache_dir(&cache);
    let mut mcp = Mcp {
        server,
        store: Box::new(store),
        adapter: &ad,
    };

    // Default search: byte-for-byte the old result shape, no dependency hits.
    let plain = mcp.ok("a", "search_symbols", json!({ "query": "Model" }));
    assert_eq!(
        plain,
        json!({ "mode": "exact", "matches": [] }),
        "{plain:#}"
    );
    let repo_only = mcp.ok("a", "search_symbols", json!({ "query": "fn0" }));
    let explicit_off = mcp.ok(
        "a",
        "search_symbols",
        json!({ "query": "fn0", "include_deps": false }),
    );
    assert_eq!(repo_only, explicit_off);
    assert!(repo_only.get("deps").is_none());
    assert!(
        !cache.exists(),
        "include_deps=false must not build an index"
    );

    // include_deps: repo hits first (unchanged), then tagged dependency hits.
    let with_deps = mcp.ok(
        "a",
        "search_symbols",
        json!({ "query": "fn0", "include_deps": true }),
    );
    assert_eq!(with_deps["matches"], repo_only["matches"], "{with_deps:#}");
    let first = &with_deps["deps"];
    assert_eq!(first["available"], true, "{with_deps:#}");
    assert_eq!(first["read_only"], true);
    assert_eq!(first["cache_hit"], false, "first use builds the index");
    let db_path = std::path::PathBuf::from(first["db_path"].as_str().unwrap());
    assert!(db_path.starts_with(&cache) && !db_path.starts_with(&repo));
    let hash1 = first["lockfile_hash"].as_str().unwrap().to_string();

    let found = mcp.ok(
        "a",
        "search_symbols",
        json!({ "query": "Model", "include_deps": true }),
    );
    assert_eq!(
        found["deps"]["cache_hit"], true,
        "same lockfiles: no re-index"
    );
    let model = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "Model")
        .unwrap_or_else(|| panic!("no Model hit: {found:#}"))
        .clone();
    assert_eq!(model["source"], "dependency");
    assert_eq!(model["package"], "laravel/framework");
    assert_eq!(model["read_only"], true);
    assert_eq!(
        model["path"],
        "vendor/laravel/framework/src/Eloquent/Model.php"
    );
    assert_eq!(
        model["contract"],
        "abstract class Model implements \\ArrayAccess"
    );
    let greet = mcp.ok(
        "a",
        "search_symbols",
        json!({ "query": "greet someone", "mode": "semantic", "include_deps": true }),
    );
    let greet_hit = greet["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["package"] == "@types/demo" && h["name"] == "greet")
        .unwrap_or_else(|| panic!("no @types/demo greet hit: {greet:#}"))
        .clone();
    assert_eq!(greet_hit["source"], "dependency");
    let hidden = mcp.ok(
        "a",
        "search_symbols",
        json!({ "query": "hidden", "include_deps": true }),
    );
    assert_eq!(
        hidden["deps"]["match_count"], 0,
        "private methods are not indexed"
    );

    // Reading a dependency symbol returns its exact signature and body.
    let model_id = model["symbol_id"].as_str().unwrap().to_string();
    assert!(
        model_id.starts_with("dep:php:laravel/framework:"),
        "{model_id}"
    );
    let read = mcp.ok("a", "read_dependency", json!({ "symbol_id": model_id }));
    assert_eq!(read["source"], "dependency");
    assert_eq!(read["read_only"], true);
    let body = read["symbol"]["body"].as_str().unwrap();
    assert!(
        body.starts_with("abstract class Model implements \\ArrayAccess\n{")
            && body.contains("public function save(array $options = []): bool")
            && body.ends_with('}'),
        "{body}"
    );
    assert_eq!(read["symbol"]["doc"], "Eloquent base model.");
    let via_read_symbol = mcp.ok("a", "read_symbol", json!({ "symbol_id": model_id }));
    assert_eq!(via_read_symbol["symbol"], read["symbol"]);
    let greet_read = mcp.ok(
        "a",
        "read_dependency",
        json!({ "symbol_id": greet_hit["symbol_id"] }),
    );
    assert_eq!(
        greet_read["symbol"]["body"],
        "export declare function greet(name: string): string;"
    );
    assert!(
        mcp.err("a", "read_dependency", json!({ "symbol_id": "s0_0" }))
            .contains("not a dependency symbol id")
    );

    // A fresh server (new process) reopens the keyed cache file without re-indexing.
    let modified = fs::metadata(&db_path).unwrap().modified().unwrap();
    let mut reopened = SgpServer::new(3, 64)
        .with_repo_root(&repo)
        .with_dep_cache_dir(&cache);
    let again = reopened.handle(
        &mut *mcp.store,
        &ad,
        &ToolRequest {
            session_id: "b".into(),
            tool: "search_symbols".into(),
            params: json!({ "query": "Model", "include_deps": true }),
        },
    );
    assert!(again.ok, "{:#}", again.result);
    assert_eq!(again.result["deps"]["cache_hit"], true);
    assert_eq!(again.result["deps"]["db_path"], first["db_path"]);
    assert_eq!(
        fs::metadata(&db_path).unwrap().modified().unwrap(),
        modified
    );

    // Editing composer.lock re-keys: a new index file, built once.
    fs::write(
        repo.join("composer.lock"),
        "{\"packages\": [{\"name\": \"laravel/framework\", \"version\": \"12.0\"}]}",
    )
    .unwrap();
    let rekeyed = mcp.ok(
        "a",
        "search_symbols",
        json!({ "query": "Model", "include_deps": true }),
    );
    assert_eq!(rekeyed["deps"]["cache_hit"], false, "{rekeyed:#}");
    assert_ne!(rekeyed["deps"]["lockfile_hash"], json!(hash1));
    assert_ne!(rekeyed["deps"]["db_path"], first["db_path"]);

    // Transactions can never stage a dependency symbol.
    let tx = mcp.begin("a");
    for (tool, params) in [
        (
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": model_id, "body": "class Model {}" }),
        ),
        (
            "replace_in_symbol",
            json!({ "tx_id": tx, "symbol_id": model_id, "old": "Model", "new": "Evil" }),
        ),
        (
            "rename_symbol",
            json!({ "tx_id": tx, "symbol_id": model_id, "new_name": "Evil" }),
        ),
        (
            "delete_symbol",
            json!({ "tx_id": tx, "symbol_id": model_id }),
        ),
        (
            "move_symbol",
            json!({ "tx_id": tx, "symbol_id": model_id, "container_id": "c0" }),
        ),
    ] {
        let err = mcp.err("a", tool, params);
        assert!(err.contains("read-only"), "{tool}: {err}");
    }
    mcp.ok(
        "a",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "s0_0", "body": "fn0x0 v2" }),
    );
    mcp.ok(
        "a",
        "commit",
        json!({ "tx_id": tx, "message": "repo edit" }),
    );
    let head = mcp.head();
    assert!(head.symbols.keys().all(|sid| !sid.starts_with("dep:")));
    assert!(
        head.containers
            .values()
            .all(|c| !c.path_meta.starts_with("vendor/")
                && !c.path_meta.starts_with("node_modules/"))
    );

    // export_git and gc_sweep never see the dependency cache.
    let out = tmp.join("export");
    mcp.ok(
        "a",
        "export_git",
        json!({ "out_dir": out.to_str().unwrap() }),
    );
    let exported = small_tree(&out);
    assert!(!exported.is_empty());
    for (path, bytes) in &exported {
        assert!(
            !path.starts_with("vendor")
                && !path.starts_with("node_modules")
                && !path.contains("sace-deps"),
            "export wrote a dependency file: {path}"
        );
        assert!(
            !String::from_utf8_lossy(bytes).contains("class Model"),
            "{path}"
        );
    }
    mcp.ok("a", "gc_sweep", json!({}));
    let after_gc = mcp.ok(
        "a",
        "read_dependency",
        json!({ "symbol_id": greet_hit["symbol_id"] }),
    );
    assert_eq!(after_gc["symbol"], greet_read["symbol"]);
    assert!(db_path.is_file(), "keyed caches survive gc_sweep");
    let _ = fs::remove_dir_all(&tmp);
}
