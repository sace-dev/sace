//! End-to-end tests for Markdown `plan_move_containers` across `MarkdownAdapter`,
//! `MarkdownOverlay`, and `CommitEngine` (including strict link validation and projection).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_adapter_md::{LinkRatchet, MarkdownAdapter, MarkdownOverlay};
use sace_engine::{
    CommitEngine, CompatClass, ContainerMoveRequest, LanguageAdapter, MemberIndex, MemoryStore,
    MovePlan, RouterAdapter, SoundnessMode,
};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

/// Minimal mock Rust adapter for testing `MarkdownOverlay` with a polyglot snapshot.
#[derive(Debug)]
struct MockRust;

impl LanguageAdapter for MockRust {
    fn language(&self) -> &'static str {
        "rust"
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
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old == new {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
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
        let ctr = snapshot.containers.get(cid).ok_or("no container")?;
        let text: String = snapshot
            .live_symbols_in_container(cid)
            .into_iter()
            .map(|sv| sv.body.as_str())
            .collect();
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }
}

fn build_md_snapshot(md: &MarkdownAdapter, files: &[(&str, &str)]) -> Snapshot {
    let mut merged = Snapshot::default();
    for (path, content) in files {
        let part = md.parse_in_memory(path, content).unwrap();
        merged.containers.extend(part.containers);
        merged.symbols.extend(part.symbols);
    }
    md.relink(&mut merged, None, None);
    merged
}

struct MoveHarness {
    store: MemoryStore,
    engine: CommitEngine,
    adapter: Box<dyn LanguageAdapter>,
}

impl MoveHarness {
    fn new_markdown(files: &[(&str, &str)], ratchet: LinkRatchet) -> Self {
        let md = MarkdownAdapter::new().with_ratchet(ratchet);
        let snap = build_md_snapshot(&md, files);
        Self::from_snapshot(snap, Box::new(md))
    }

    fn new_overlay(files: &[(&str, &str)], code_paths: &[&str]) -> Self {
        let md = MarkdownAdapter::new().with_ratchet(LinkRatchet::Strict);
        let mut snap = build_md_snapshot(&md, files);
        for path in code_paths {
            let cid = format!("ctr_rs_{}", sace_model::sha256_hex(path.as_bytes()));
            let sid = format!("sym_rs_{}", sace_model::sha256_hex(path.as_bytes()));
            let mut ctr = Container::new(cid.clone(), "rust", "module", *path, false);
            ctr.members.push(sid.clone());
            ctr.rehash();
            let mut sv = SymbolVersion {
                symbol_id: sid.clone(),
                alive: true,
                language: "rust".into(),
                kind: "function".into(),
                display_name: "entry".into(),
                namespace: "value".into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "pub".into(),
                body: "pub fn entry() {}\n".into(),
                doc: String::new(),
                contract: Contract::new("rust", "pub fn entry()"),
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
        md.relink(&mut snap, None, None);
        let router = RouterAdapter::new().with("rust", Box::new(MockRust));
        let overlay = MarkdownOverlay::new(Box::new(router), md);
        Self::from_snapshot(snap, Box::new(overlay))
    }

    fn from_snapshot(snap: Snapshot, adapter: Box<dyn LanguageAdapter>) -> Self {
        let (store, _) = MemoryStore::init_with_root(snap, "main");
        Self {
            store,
            engine: CommitEngine::new(4),
            adapter,
        }
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }

    fn paths(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .head()
            .containers
            .values()
            .map(|c| c.path_meta.clone())
            .collect();
        out.sort();
        out
    }

    fn projected(&self, path: &str) -> String {
        let snap = self.head();
        let ctr = snap
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap_or_else(|| panic!("no container at `{path}`"));
        self.adapter
            .project_container(&snap, &ctr.container_id)
            .unwrap()
            .files[path]
            .clone()
    }

    fn plan(&self, moves: &[(&str, &str)]) -> Result<MovePlan, String> {
        let reqs: Vec<ContainerMoveRequest> = moves
            .iter()
            .map(|(from, to)| ContainerMoveRequest {
                from_path: (*from).into(),
                to_path: (*to).into(),
            })
            .collect();
        self.adapter.plan_move_containers(&self.head(), &reqs)
    }

    fn apply_and_commit(&mut self, plan: &MovePlan) {
        let base = self.head();
        let tx = self
            .engine
            .begin_tx(&mut self.store, "tester", "main")
            .unwrap();
        let stage = self.engine.begin_deferred(tx).unwrap();
        let by_path: BTreeMap<&str, &Container> = base
            .containers
            .values()
            .map(|c| (c.path_meta.as_str(), c))
            .collect();
        let index = MemberIndex::new(&base);
        let mut new_cids = Vec::new();

        for rename in &plan.container_renames {
            let old = by_path[rename.from_path.as_str()];
            let parsed = self
                .adapter
                .parse_in_memory(&rename.to_path, "")
                .expect("parse destination id");
            let new_cid = parsed
                .containers
                .values()
                .find(|c| c.path_meta == rename.to_path)
                .unwrap()
                .container_id
                .clone();
            let mut ctr = Container::new(
                new_cid.clone(),
                old.language.clone(),
                old.kind.clone(),
                rename.to_path.clone(),
                old.ordering_sensitive,
            );
            ctr.rehash();
            self.engine
                .stage_create_container(&self.store, tx, ctr)
                .unwrap();
            let bodies: BTreeMap<&str, &str> = rename
                .symbol_rewrites
                .iter()
                .map(|w| (w.symbol_id.as_str(), w.body.as_str()))
                .collect();
            for sv in index.live(&old.container_id) {
                let mut next = sv.moved(new_cid.as_str());
                if let Some(body) = bodies.get(sv.symbol_id.as_str()) {
                    next.body = (*body).to_string();
                }
                next.rehash();
                let touched = BTreeSet::from([old.container_id.clone(), new_cid.clone()]);
                self.engine
                    .stage_write(&self.store, self.adapter.as_ref(), tx, next, touched)
                    .unwrap();
            }
            self.engine
                .stage_delete_container(
                    &self.store,
                    self.adapter.as_ref(),
                    tx,
                    old.container_id.clone(),
                    false,
                )
                .unwrap();
            new_cids.push(new_cid);
        }

        for rewrite in &plan.file_rewrites {
            for w in &rewrite.symbol_rewrites {
                let mut next = base.symbols[&w.symbol_id].clone();
                next.body.clone_from(&w.body);
                next.rehash();
                self.engine
                    .stage_write(
                        &self.store,
                        self.adapter.as_ref(),
                        tx,
                        next,
                        BTreeSet::new(),
                    )
                    .unwrap();
            }
        }

        let seeds: BTreeSet<String> = new_cids.iter().cloned().collect();
        let overlay = self
            .engine
            .tx_overlay_closure(&self.store, tx, &seeds)
            .unwrap();
        let idx = MemberIndex::new(&overlay);
        for cid in &new_cids {
            for &sv in idx.live(cid) {
                let (refs, contract) = self.adapter.analyze_symbol(&overlay, sv).unwrap();
                if refs != sv.refs || contract != sv.contract {
                    let mut next = sv.clone();
                    next.refs = refs;
                    next.contract = contract;
                    next.rehash();
                    self.engine
                        .stage_write(
                            &self.store,
                            self.adapter.as_ref(),
                            tx,
                            next,
                            BTreeSet::new(),
                        )
                        .unwrap();
                }
            }
        }

        self.engine
            .finish_deferred(&self.store, self.adapter.as_ref(), stage, true)
            .unwrap();
        self.engine
            .commit(&mut self.store, self.adapter.as_ref(), tx)
            .unwrap();
    }
}

#[test]
fn moves_standalone_markdown_note_dry_run_commit_and_projection() {
    let note_text = "# Note\n\nOrdinary standalone note with [site](https://example.com).\n";
    let mut h = MoveHarness::new_markdown(&[("docs/note.md", note_text)], LinkRatchet::Strict);

    // Dry run: plan succeeds without mutating HEAD.
    let plan = h.plan(&[("docs/note.md", "docs/archive/note.md")]).unwrap();
    assert_eq!(plan.container_renames.len(), 1);
    assert_eq!(plan.container_renames[0].from_path, "docs/note.md");
    assert_eq!(plan.container_renames[0].to_path, "docs/archive/note.md");
    assert!(plan.container_renames[0].symbol_rewrites.is_empty());
    assert!(plan.file_rewrites.is_empty());
    assert_eq!(h.paths(), vec!["docs/note.md"]);

    // Real commit + projection.
    h.apply_and_commit(&plan);
    assert_eq!(h.paths(), vec!["docs/archive/note.md"]);
    assert_eq!(h.projected("docs/archive/note.md"), note_text);
}

#[test]
fn rewrites_incoming_and_outgoing_links_while_preserving_code_blocks_and_external_urls() {
    let mut h = MoveHarness::new_markdown(
        &[
            (
                "README.md",
                "# Repo\n\nSee [Guide](docs/guide.md#install).\n",
            ),
            (
                "docs/index.md",
                "# Docs\n\n\
                 Read [guide](./guide.md#install \"Install Guide\") and [ref][g].\n\
                 Also see [spaced](<./my notes.md#Details>).\n\n\
                 [g]: ./guide.md#install \"Ref Title\"\n\n\
                 ```md\n\
                 [untouched](./guide.md#install)\n\
                 [g]: ./guide.md#install\n\
                 ```\n\n\
                 Inline `[also-untouched](./guide.md)` and [ext](https://example.com/guide.md).\n",
            ),
            (
                "docs/guide.md",
                "# Guide\n\n\
                 ## Install\n\n\
                 See [ref](../README.md \"Home\") and [self](#install) and [docs](https://docs.rs).\n\n\
                 ```sh\n\
                 cat ../README.md\n\
                 echo '[fake](../README.md)'\n\
                 ```\n",
            ),
            (
                "docs/my notes.md",
                "# Notes\n\n## Details\n\nBack to [guide](./guide.md).\n",
            ),
        ],
        LinkRatchet::Strict,
    );

    let plan = h
        .plan(&[("docs/guide.md", "docs/guides/guide.md")])
        .unwrap();
    h.apply_and_commit(&plan);

    assert_eq!(
        h.paths(),
        vec![
            "README.md",
            "docs/guides/guide.md",
            "docs/index.md",
            "docs/my notes.md",
        ]
    );

    let index = h.projected("docs/index.md");
    assert!(
        index.contains("[guide](./guides/guide.md#install \"Install Guide\")"),
        "{index}"
    );
    assert!(
        index.contains("[g]: ./guides/guide.md#install \"Ref Title\""),
        "{index}"
    );
    assert!(
        index.contains("[spaced](<./my notes.md#Details>)"),
        "{index}"
    );
    assert!(index.contains("[untouched](./guide.md#install)"), "{index}");
    assert!(index.contains("`[also-untouched](./guide.md)`"), "{index}");
    assert!(
        index.contains("[ext](https://example.com/guide.md)"),
        "{index}"
    );

    let guide = h.projected("docs/guides/guide.md");
    assert!(guide.contains("[ref](../../README.md \"Home\")"), "{guide}");
    assert!(guide.contains("[self](#install)"), "{guide}");
    assert!(guide.contains("[docs](https://docs.rs)"), "{guide}");
    assert!(guide.contains("echo '[fake](../README.md)'"), "{guide}");

    let readme = h.projected("README.md");
    assert!(
        readme.contains("[Guide](docs/guides/guide.md#install)"),
        "{readme}"
    );

    let notes = h.projected("docs/my notes.md");
    assert!(notes.contains("[guide](./guides/guide.md)"), "{notes}");
}

#[test]
fn comoves_two_mutually_linked_docs_in_one_batch() {
    let mut h = MoveHarness::new_markdown(
        &[
            (
                "README.md",
                "# Root\n\nSee [A](docs/a.md#sec-a) and [B](docs/b.md#sec-b).\n",
            ),
            (
                "docs/a.md",
                "# A\n\n## Sec A\n\nLink to [B](./b.md#sec-b) and [root](../README.md).\n",
            ),
            (
                "docs/b.md",
                "# B\n\n## Sec B\n\nLink to [A](./a.md#sec-a) and [root](../README.md).\n",
            ),
        ],
        LinkRatchet::Strict,
    );

    // Move docs/a.md and docs/b.md into different subdirectories in one batch.
    let plan = h
        .plan(&[
            ("docs/a.md", "docs/alpha/a.md"),
            ("docs/b.md", "notes/beta/b.md"),
        ])
        .unwrap();
    h.apply_and_commit(&plan);

    let a = h.projected("docs/alpha/a.md");
    assert!(a.contains("[B](../../notes/beta/b.md#sec-b)"), "{a}");
    assert!(a.contains("[root](../../README.md)"), "{a}");

    let b = h.projected("notes/beta/b.md");
    assert!(b.contains("[A](../../docs/alpha/a.md#sec-a)"), "{b}");
    assert!(b.contains("[root](../../README.md)"), "{b}");

    let readme = h.projected("README.md");
    assert!(readme.contains("[A](docs/alpha/a.md#sec-a)"), "{readme}");
    assert!(readme.contains("[B](notes/beta/b.md#sec-b)"), "{readme}");
}

#[test]
fn directory_move_and_overlay_preserve_internal_links_and_update_code_links() {
    let mut h = MoveHarness::new_overlay(
        &[
            (
                "README.md",
                "# Home\n\nSee [A](docs/a.md) and [dir](./docs/).\n",
            ),
            (
                "docs/a.md",
                "# A\n\nSibling [B](./b.md) and [code](../src/lib.rs).\n",
            ),
            ("docs/b.md", "# B\n\nBack to [A](a.md).\n"),
        ],
        &["src/lib.rs"],
    );

    let plan = h.plan(&[("docs/", "archive/docs/")]).unwrap();
    h.apply_and_commit(&plan);

    let a = h.projected("archive/docs/a.md");
    assert!(
        a.contains("[B](./b.md)"),
        "sibling relative link unchanged: {a}"
    );
    assert!(
        a.contains("[code](../../src/lib.rs)"),
        "code link updated: {a}"
    );
    let b = h.projected("archive/docs/b.md");
    assert!(
        b.contains("[A](a.md)"),
        "sibling relative link unchanged: {b}"
    );
    let readme = h.projected("README.md");
    assert!(readme.contains("[A](archive/docs/a.md)"), "{readme}");
    assert!(readme.contains("[dir](./archive/docs/)"), "{readme}");
}

#[test]
fn rejects_collisions_path_traversal_and_non_markdown_fail_closed() {
    let h = MoveHarness::new_overlay(
        &[("docs/a.md", "# A\n"), ("docs/b.md", "# B\n")],
        &["src/lib.rs"],
    );

    // Collision with an existing unmoved container.
    let err = h.plan(&[("docs/a.md", "docs/b.md")]).unwrap_err();
    assert!(err.contains("already exists"), "{err}");

    // Duplicate destinations in one batch.
    let err = h
        .plan(&[("docs/a.md", "docs/out.md"), ("docs/b.md", "docs/out.md")])
        .unwrap_err();
    assert!(err.contains("duplicate"), "{err}");

    // Path traversal & invalid paths.
    for bad in [
        "../outside.md",
        "docs/../../outside.md",
        "/etc/passwd.md",
        "docs//double.md",
        "docs/./dot.md",
        "docs\\win.md",
    ] {
        let err = h.plan(&[("docs/a.md", bad)]).unwrap_err();
        assert!(err.contains("invalid"), "for `{bad}` got: {err}");
    }

    // Non-markdown destination extension.
    let err = h.plan(&[("docs/a.md", "docs/a.txt")]).unwrap_err();
    assert!(err.contains(".md or .mdc"), "{err}");

    // Missing source container.
    let err = h.plan(&[("docs/missing.md", "docs/out.md")]).unwrap_err();
    assert!(
        err.contains("no container") || err.contains("no Markdown"),
        "{err}"
    );

    // Non-markdown container move fails closed.
    let err = h.plan(&[("src/lib.rs", "src/other.md")]).unwrap_err();
    assert!(
        err.contains("does not support plan_move_containers"),
        "{err}"
    );
}

#[test]
fn rejects_file_vs_directory_prefix_collisions_fail_closed() {
    let h = MoveHarness::new_overlay(
        &[
            ("docs/guide.md", "# Guide\n"),
            ("other.md", "# Other\n"),
            ("nested/dir.md/child.md", "# Child\n"),
        ],
        &["src/lib.rs"],
    );

    let err = h.plan(&[("other.md", "docs/guide.md/sub.md")]).unwrap_err();
    assert!(err.contains("collides"), "{err}");

    let err = h.plan(&[("other.md", "nested/dir.md")]).unwrap_err();
    assert!(err.contains("collides"), "{err}");

    let err = h.plan(&[("other.md", "src/lib.rs/other.md")]).unwrap_err();
    assert!(err.contains("collides"), "{err}");

    let err = h
        .plan(&[
            ("docs/guide.md", "out/doc.md"),
            ("other.md", "out/doc.md/sub.md"),
        ])
        .unwrap_err();
    assert!(err.contains("collides"), "{err}");
}
