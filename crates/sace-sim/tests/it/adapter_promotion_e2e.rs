//! Atomic live adapter promotion, end to end and under a seeded DST
//! (`models/adapter_promotion.qnt`, `proofs/SACE/AdapterPromotion.lean`).
//!
//! 1. A file tracked from Day 0 by an opaque passthrough adapter (ONE `document` symbol) is
//!    promoted LIVE to the built-in SQL AST adapter on a real `SqliteStore` driven through the
//!    real `SgpServer`: byte-exact round trip, symbol-level `search_symbols` / `callers`
//!    immediately, a concurrent tx on an unrelated container still commits, a concurrent tx on
//!    the promoted container is refused with a standard MVCC conflict.
//! 2. A byte-mismatching adapter is rejected and leaves `main` untouched.
//! 3. A 48-seed DST: random schemas, random adapter faults (byte mismatch, diagnostics) and random
//!    concurrent `main` commits between plan and commit. Every run either lands ONE commit that
//!    preserves the bytes of every promoted container and leaves everything else untouched, or
//!    writes nothing at all.

use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter, SoundnessMode,
};
use sace_model::{
    Commit, Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use sace_server::promote::{self, PromotionError};
use sace_sgp::{SgpServer, ToolRequest};
use sace_sim::SplitMix64;
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Opaque passthrough adapter: ONE `document` symbol per file, byte-exact by construction.
/// `mangle` appends to every projection (a broken adapter the byte-exact gate must reject).
struct Passthrough {
    language: &'static str,
    mangle: bool,
}

impl LanguageAdapter for Passthrough {
    fn language(&self) -> &str {
        self.language
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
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
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut text: String = ctr
            .members
            .iter()
            .filter_map(|m| snapshot.symbols.get(m))
            .filter(|sv| sv.alive)
            .map(|sv| sv.body.as_str())
            .collect();
        if self.mangle {
            text.push_str("\n-- mangled\n");
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }
    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let files: Vec<(String, String)> = rel_paths
            .iter()
            .map(|p| {
                fs::read_to_string(Path::new(repo_root).join(p))
                    .map(|t| (p.clone(), t))
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<_, _>>()?;
        Ok(day0_snapshot(self.language, &files))
    }
}

/// Every `(path, body)` as one opaque `document` symbol of `language`.
fn day0_snapshot(language: &str, files: &[(String, String)]) -> Snapshot {
    let mut snap = Snapshot::default();
    for (path, body) in files {
        let slug: String = path
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let cid = format!("ctr_{language}_{slug}");
        let sid = format!("sym_{language}_{slug}__document");
        let mut ctr = Container::new(cid.clone(), language, "file", path.clone(), true);
        ctr.members.push(sid.clone());
        ctr.rehash();
        let mut sv = SymbolVersion {
            symbol_id: sid.clone(),
            alive: true,
            language: language.to_string(),
            kind: "document".into(),
            display_name: path.clone(),
            namespace: path.clone(),
            container_id: cid.clone(),
            parent_id: None,
            visibility: "public".into(),
            body: body.clone(),
            doc: String::new(),
            contract: Contract::new(language, ""),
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
        snap.containers.insert(cid, ctr);
        snap.symbols.insert(sid, sv);
    }
    snap.compute_id();
    snap
}

fn text_router() -> RouterAdapter {
    RouterAdapter::new().with(
        "text",
        Box::new(Passthrough {
            language: "text",
            mangle: false,
        }),
    )
}

fn combined_router() -> RouterAdapter {
    text_router().with("sql", Box::new(sace_adapter_sql::SqlAdapter::new()))
}

fn sql_only() -> RouterAdapter {
    RouterAdapter::new().with("sql", Box::new(sace_adapter_sql::SqlAdapter::new()))
}

fn mangling_sql() -> RouterAdapter {
    RouterAdapter::new().with(
        "sql",
        Box::new(Passthrough {
            language: "sql",
            mangle: true,
        }),
    )
}

fn sql_langs() -> BTreeSet<String> {
    BTreeSet::from(["sql".to_string()])
}

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_promote_{tag}_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn head_of(store: &dyn ObjectStore) -> (Commit, Snapshot) {
    let commit = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
    let snap = store.get_snapshot(&commit.snapshot_id).unwrap();
    (commit, snap)
}

fn by_path<'a>(snap: &'a Snapshot, path: &str) -> &'a Container {
    snap.containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap_or_else(|| panic!("no container at {path}"))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the `before_write` journal hook signature of `commit_promotion`"
)]
fn no_journal(_: &Commit) -> Result<(), PromotionError> {
    Ok(())
}

const SCHEMA: &str = "-- core schema\nCREATE TABLE users (\n  id INT PRIMARY KEY,\n  email TEXT NOT NULL\n);\n\nCREATE TABLE orders (\n  id INT PRIMARY KEY,\n  user_id INT REFERENCES users(id),\n  total_cents INT NOT NULL\n);\n\nCREATE INDEX orders_by_user ON orders (user_id);\n";

const NOTES: &str = "release notes\n- nothing yet\n";

struct Mcp {
    server: SgpServer,
    store: SqliteStore,
}

impl Mcp {
    fn tool(
        &mut self,
        adapter: &dyn LanguageAdapter,
        agent: &str,
        tool: &str,
        params: Value,
    ) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            adapter,
            &ToolRequest {
                session_id: agent.into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(
        &mut self,
        adapter: &dyn LanguageAdapter,
        agent: &str,
        tool: &str,
        params: Value,
    ) -> Value {
        let (ok, result) = self.tool(adapter, agent, tool, params);
        assert!(ok, "`{tool}` failed: {result}");
        result
    }
}

#[test]
fn passthrough_file_promotes_live_to_sql_ast_with_mvcc_safety() {
    let tmp = unique_tmp("e2e");
    let files = vec![
        ("db/schema.sql".to_string(), SCHEMA.to_string()),
        ("NOTES.txt".to_string(), NOTES.to_string()),
    ];
    let mut store = SqliteStore::open(tmp.join("repo.sace.db"), 16).unwrap();
    store
        .ensure_root(day0_snapshot("text", &files), "main")
        .unwrap();
    let mut mcp = Mcp {
        server: SgpServer::new(2, 10),
        store,
    };
    // Day 0: the router only knows the opaque passthrough.
    let day0 = text_router();
    let (_, before) = head_of(&mcp.store);
    let schema_doc = by_path(&before, "db/schema.sql").members[0].clone();
    let notes_doc = by_path(&before, "NOTES.txt").members[0].clone();
    assert_eq!(before.symbols[&schema_doc].kind, "document");

    // Two agents are mid-flight when the promotion lands.
    let tx_unrelated = mcp.ok(&day0, "agent-a", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    mcp.ok(
        &day0,
        "agent-a",
        "replace_in_symbol",
        json!({ "tx_id": tx_unrelated, "symbol_id": notes_doc, "old": "nothing yet", "new": "sql promoted" }),
    );
    let tx_promoted = mcp.ok(&day0, "agent-b", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    mcp.ok(
        &day0,
        "agent-b",
        "replace_in_symbol",
        json!({ "tx_id": tx_promoted, "symbol_id": schema_doc, "old": "email TEXT NOT NULL", "new": "email TEXT" }),
    );

    // Live promotion (the registry's hot swap is `combined` from here on).
    let combined = combined_router();
    let plan = promote::plan_promotion(
        head_of(&mcp.store),
        &combined,
        &sql_only(),
        &sql_langs(),
        &tmp.join("scratch"),
    )
    .unwrap();
    assert_eq!(plan.promoted.len(), 1);
    let commit = promote::commit_promotion(
        &mut mcp.store,
        &plan,
        "promoter",
        "promote sql",
        Some(1),
        &mut no_journal,
    )
    .unwrap();
    let (head, after) = head_of(&mcp.store);
    assert_eq!(head.commit_id, commit.commit_id);
    let sql_ctr = by_path(&after, "db/schema.sql");
    assert_eq!(sql_ctr.language, "sql");
    assert!(sql_ctr.members.len() >= 3, "{:?}", sql_ctr.members);
    assert_eq!(
        combined
            .project_container(&after, &sql_ctr.container_id)
            .unwrap()
            .files["db/schema.sql"],
        SCHEMA,
        "byte-exact round trip"
    );
    assert!(
        !after.symbols[&schema_doc].alive,
        "opaque document tombstoned"
    );
    assert_eq!(by_path(&after, "NOTES.txt"), by_path(&before, "NOTES.txt"));

    // Symbol-level queries work immediately.
    let found = mcp.ok(
        &combined,
        "reader",
        "search_symbols",
        json!({ "query": "users" }),
    );
    let users = after
        .symbols
        .values()
        .find(|sv| sv.alive && sv.language == "sql" && sv.display_name == "users")
        .unwrap()
        .symbol_id
        .clone();
    assert!(found.to_string().contains(&users), "{found}");
    let orders = after
        .symbols
        .values()
        .find(|sv| sv.alive && sv.language == "sql" && sv.display_name == "orders")
        .unwrap()
        .symbol_id
        .clone();
    let callers = mcp.ok(
        &combined,
        "reader",
        "callers",
        json!({ "symbol_id": users }),
    );
    assert!(
        callers.to_string().contains(&orders),
        "callers(users) = {callers}"
    );

    // Unrelated concurrent tx: rebases and commits cleanly.
    let (ok, result) = mcp.tool(
        &combined,
        "agent-a",
        "commit",
        json!({ "tx_id": tx_unrelated }),
    );
    assert!(ok, "unrelated tx must commit: {result}");
    // Concurrent edit of the promoted container: refused (never silently overwrites the AST).
    let (ok, result) = mcp.tool(
        &combined,
        "agent-b",
        "commit",
        json!({ "tx_id": tx_promoted }),
    );
    assert!(
        !ok,
        "edit of the pre-promotion document must conflict: {result}"
    );
    assert!(
        result.to_string().to_ascii_lowercase().contains("conflict"),
        "{result}"
    );
    let (_, now) = head_of(&mcp.store);
    assert_eq!(
        combined
            .project_container(&now, &by_path(&now, "db/schema.sql").container_id)
            .unwrap()
            .files["db/schema.sql"],
        SCHEMA,
        "the refused edit left the promoted bytes intact"
    );
    assert!(now.symbols[&notes_doc].body.contains("sql promoted"));

    // A fresh tx edits the promoted AST at symbol level, validated by the SQL adapter.
    let tx = mcp.ok(&combined, "agent-b", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    mcp.ok(
        &combined,
        "agent-b",
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": users, "old": "email TEXT NOT NULL", "new": "email TEXT NOT NULL,\n  name TEXT" }),
    );
    mcp.ok(&combined, "agent-b", "commit", json!({ "tx_id": tx }));
    let (_, edited) = head_of(&mcp.store);
    assert!(edited.symbols[&users].body.contains("name TEXT"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn byte_mismatch_rollback_leaves_graph_untouched() {
    let tmp = unique_tmp("mismatch");
    let files = vec![("db/schema.sql".to_string(), SCHEMA.to_string())];
    let mut store = SqliteStore::open(tmp.join("repo.sace.db"), 16).unwrap();
    store
        .ensure_root(day0_snapshot("text", &files), "main")
        .unwrap();
    let (base, before) = head_of(&store);
    let err = promote::plan_promotion(
        head_of(&store),
        &combined_router(),
        &mangling_sql(),
        &sql_langs(),
        &tmp.join("scratch"),
    )
    .unwrap_err();
    let PromotionError::Failed { path, reason } = &err else {
        panic!("{err}");
    };
    assert_eq!(path, "db/schema.sql");
    assert!(reason.contains("byte-exact"), "{reason}");
    let (now, after) = head_of(&store);
    assert_eq!(now, base);
    assert_eq!(after, before);
    let _ = fs::remove_dir_all(&tmp);
}

/// Random schema: `n` tables, each later one referencing an earlier one.
fn random_schema(rng: &mut SplitMix64, file: usize) -> String {
    let n = 1 + rng.gen_range(3);
    let mut out = format!("-- generated file {file}\n");
    for t in 0..n {
        write!(out, "CREATE TABLE t{file}_{t} (\n  id INT PRIMARY KEY").unwrap();
        if t > 0 {
            let target = rng.gen_range(t);
            write!(out, ",\n  ref_id INT REFERENCES t{file}_{target}(id)").unwrap();
        }
        out.push_str("\n);\n\n");
    }
    out
}

#[derive(Debug, Clone, Copy)]
enum Fault {
    None,
    Mangle,
    Diagnostic,
}

#[derive(Debug, Clone, Copy)]
enum Concurrent {
    None,
    Unrelated,
    Candidate,
}

#[test]
fn seeded_dst_promotion_is_atomic_and_fail_closed() {
    let combined = combined_router();
    let mut outcomes: BTreeMap<&'static str, usize> = BTreeMap::new();
    for seed in 0..48_u64 {
        let mut rng = SplitMix64::new(0x5ace_0068 ^ seed);
        let fault = match rng.gen_range(4) {
            0 => Fault::Mangle,
            1 => Fault::Diagnostic,
            _ => Fault::None,
        };
        let concurrent = match rng.gen_range(3) {
            0 => Concurrent::Unrelated,
            1 => Concurrent::Candidate,
            _ => Concurrent::None,
        };
        let sql_files = 1 + rng.gen_range(3);
        let mut files: Vec<(String, String)> = (0..sql_files)
            .map(|i| (format!("db/f{i}.sql"), random_schema(&mut rng, i)))
            .collect();
        if matches!(fault, Fault::Diagnostic) {
            files.push((
                "db/broken.sql".into(),
                "CREATE TABLE broken (\n  note TEXT DEFAULT 'oops\n);\n".into(),
            ));
        }
        files.push(("README.txt".into(), format!("seed {seed}\n")));
        let mut store = MemoryStore::new();
        let root = day0_snapshot("text", &files);
        let snap_id = store.put_snapshot(root).unwrap();
        let commit = Commit::new(vec![], snap_id, "seed", 0, BTreeSet::new());
        let cid = store.put_commit(commit).unwrap();
        store.cas_ref("main", None, cid).unwrap();
        let (base, base_snap) = head_of(&store);

        let added = if matches!(fault, Fault::Mangle) {
            mangling_sql()
        } else {
            sql_only()
        };
        let scratch = unique_tmp(&format!("dst{seed}"));
        let planned =
            promote::plan_promotion(head_of(&store), &combined, &added, &sql_langs(), &scratch);
        let _ = fs::remove_dir_all(&scratch);
        let plan = match planned {
            Err(PromotionError::Failed { .. }) => {
                assert!(
                    !matches!(fault, Fault::None),
                    "seed {seed}: clean schema refused"
                );
                assert_eq!(head_of(&store).0, base, "seed {seed}: refusal wrote");
                *outcomes.entry("refused").or_default() += 1;
                continue;
            }
            Err(e) => panic!("seed {seed}: {e}"),
            Ok(plan) => {
                assert!(
                    matches!(fault, Fault::None),
                    "seed {seed}: {fault:?} slipped through"
                );
                plan
            }
        };

        // A concurrent commit lands between plan and commit.
        let edited_path = match concurrent {
            Concurrent::None => None,
            Concurrent::Unrelated => Some("README.txt".to_string()),
            Concurrent::Candidate => Some(format!("db/f{}.sql", rng.gen_range(sql_files))),
        };
        if let Some(path) = &edited_path {
            let (head, mut snap) = head_of(&store);
            let doc = by_path(&snap, path).members[0].clone();
            let sv = snap.symbols.get_mut(&doc).unwrap();
            sv.body.push_str("-- concurrent edit\n");
            sv.sym_ver = head.seq + 1;
            sv.rehash();
            snap.compute_id();
            let id = store.put_snapshot(snap).unwrap();
            let next = Commit::new(
                vec![head.commit_id.clone()],
                id,
                "other",
                head.seq + 1,
                BTreeSet::new(),
            );
            let nid = store.put_commit(next).unwrap();
            store.cas_ref("main", Some(&head.commit_id), nid).unwrap();
        }
        let (pre, pre_snap) = head_of(&store);
        let result = promote::commit_promotion(
            &mut store,
            &plan,
            "promoter",
            "promote",
            None,
            &mut no_journal,
        );
        let (post, post_snap) = head_of(&store);
        match (concurrent, result) {
            (Concurrent::Candidate, Err(PromotionError::Conflict(_))) => {
                assert_eq!(post, pre, "seed {seed}: conflict wrote");
                *outcomes.entry("conflict").or_default() += 1;
            }
            (Concurrent::Candidate, other) => {
                panic!("seed {seed}: expected conflict, got {other:?}")
            }
            (_, Err(e)) => panic!("seed {seed}: {e}"),
            (_, Ok(commit)) => {
                assert_eq!(post.commit_id, commit.commit_id);
                assert_eq!(
                    post.parents,
                    vec![pre.commit_id.clone()],
                    "seed {seed}: one commit"
                );
                for (path, _) in files.iter().filter(|(p, _)| p.starts_with("db/")) {
                    let ctr = by_path(&post_snap, path);
                    assert_eq!(ctr.language, "sql", "seed {seed}: {path}");
                    let bytes = combined
                        .project_container(&post_snap, &ctr.container_id)
                        .unwrap();
                    let old = by_path(&base_snap, path);
                    let want = combined
                        .project_container(&base_snap, &old.container_id)
                        .unwrap();
                    assert_eq!(bytes.files, want.files, "seed {seed}: {path} byte-exact");
                }
                // Everything that was not promoted is exactly what `main` had before.
                let readme = by_path(&post_snap, "README.txt");
                assert_eq!(readme, by_path(&pre_snap, "README.txt"));
                assert_eq!(
                    post_snap.symbols[&readme.members[0]], pre_snap.symbols[&readme.members[0]],
                    "seed {seed}: unrelated container untouched"
                );
                assert!(
                    promote::promotion_candidates(&post_snap, &combined, &sql_langs()).is_empty()
                );
                *outcomes.entry("promoted").or_default() += 1;
            }
        }
    }
    eprintln!("[PROMOTION DST] outcomes over 48 seeds: {outcomes:?}");
    for kind in ["promoted", "refused", "conflict"] {
        assert!(
            outcomes.get(kind).copied().unwrap_or(0) > 0,
            "{kind} never exercised: {outcomes:?}"
        );
    }
}
