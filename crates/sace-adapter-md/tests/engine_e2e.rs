//! `CommitEngine` integration tests for the Markdown adapter: cross-doc links, heading renames,
//! doc -> code edges through [`MarkdownOverlay`], concurrent section edits, `.mdc` frontmatter
//! validation and all three link ratchets.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_adapter_md::{LANGUAGE, LinkRatchet, MarkdownAdapter, MarkdownOverlay};
use sace_engine::{
    CommitEngine, CommitError, CompatClass, LanguageAdapter, MemoryStore, ObjectStore,
    RouterAdapter, SoundnessMode, TxId,
};
use sace_model::{
    Container, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer, Snapshot,
    SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

// ─── A tiny in-memory "rust" code adapter (fixed symbols, no real parsing) ──────────────────

#[derive(Debug)]
struct MockCode;

fn code_symbol(id: &str, name: &str, cid: &str, rank: u64) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "rust".into(),
        kind: "struct".into(),
        display_name: name.into(),
        namespace: "crate".into(),
        container_id: cid.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: format!("pub struct {name};\n"),
        doc: String::new(),
        contract: Contract::new("rust", format!("struct {name}")),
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

impl LanguageAdapter for MockCode {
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
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.refs.iter().any(|e| &e.to == target))
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        snapshot: &Snapshot,
        cid: &String,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot.containers.get(cid).ok_or("no container")?;
        let text: String = ctr
            .members
            .iter()
            .filter_map(|m| snapshot.symbols.get(m))
            .map(|s| s.body.as_str())
            .collect();
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }
    fn import_repo(&self, _: &str) -> Result<Snapshot, String> {
        let mut snap = Snapshot::default();
        let mut ctr = Container::new("ctr_src_commit", "rust", "module", "src/commit.rs", false);
        for (i, (id, name)) in [
            ("sym_commit_engine", "CommitEngine"),
            ("sym_tx_handle", "TxHandle"),
        ]
        .iter()
        .enumerate()
        {
            let sv = code_symbol(id, name, "ctr_src_commit", i as u64);
            ctr.members.push(sv.symbol_id.clone());
            snap.symbols.insert(sv.symbol_id.clone(), sv);
        }
        // A second `TxHandle` elsewhere makes the bare name ambiguous.
        let mut other = Container::new("ctr_src_other", "rust", "module", "src/other.rs", false);
        let dup = code_symbol("sym_other_tx_handle", "TxHandle", "ctr_src_other", 0);
        other.members.push(dup.symbol_id.clone());
        snap.symbols.insert(dup.symbol_id.clone(), dup);
        ctr.rehash();
        other.rehash();
        snap.containers.insert(ctr.container_id.clone(), ctr);
        snap.containers.insert(other.container_id.clone(), other);
        snap.compute_id();
        Ok(snap)
    }
}

// ─── Fixture repo ───────────────────────────────────────────────────────────────────────────

const A_MD: &str = "# Guide\n\nIntro text.\n\n## Usage\n\nSee [the API](./b.md#old-heading) and [top](#guide).\nUses `CommitEngine` and `TxHandle`; source in [commit.rs](src/commit.rs).\n\n## Notes\n\nLegacy [dead](./missing.md) link, see [other](src/other.rs).\n";

const B_MD: &str = "# B\n\n## Old Heading\n\nContent.\n";
const C_MD: &str = "# C\n\n## A\n\nText a.\n\n## B\n\nLegacy [dead](./gone.md).\n";
const D_MD: &str = "# D\n\nUses `CommitEngine`; see [dead](./nowhere.md).\n";
const E_MD: &str = "# E\n\nSee [ignored](./ignored.md#x).\n";
const RULE_MDC: &str = "---\ndescription: Rust style rules\nglobs: src/**/*.rs\nalwaysApply: false\n---\n\n# Rust rules\n\nPrefer `CommitEngine` over ad-hoc commits.\n";

fn fixture_dir(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("sace-md-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join(".cursor/rules")).unwrap();
    fs::create_dir_all(base.join("src")).unwrap();
    fs::write(base.join("a.md"), A_MD).unwrap();
    fs::write(base.join("b.md"), B_MD).unwrap();
    fs::write(base.join("c.md"), C_MD).unwrap();
    fs::write(base.join("d.md"), D_MD).unwrap();
    fs::write(base.join("e.md"), E_MD).unwrap();
    // A Markdown file that exists on disk but is never imported (gitignored).
    fs::write(base.join("ignored.md"), "# X\n").unwrap();
    fs::write(base.join(".gitignore"), "ignored.md\n").unwrap();
    fs::write(base.join(".cursor/rules/rust.mdc"), RULE_MDC).unwrap();
    fs::write(base.join("src/commit.rs"), "pub struct CommitEngine;\n").unwrap();
    base
}

struct Repo {
    dir: PathBuf,
    store: MemoryStore,
    engine: CommitEngine,
    adapter: Box<dyn LanguageAdapter>,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Repo {
    fn new(name: &str, ratchet: LinkRatchet) -> Self {
        let dir = fixture_dir(name);
        let md = MarkdownAdapter::new()
            .with_ratchet(ratchet)
            .with_repo_root(&dir);
        let router = RouterAdapter::new().with("rust", Box::new(MockCode));
        let adapter: Box<dyn LanguageAdapter> =
            Box::new(MarkdownOverlay::new(Box::new(router), md));
        let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
        let (store, _) = MemoryStore::init_with_root(snap, "main");
        Self {
            dir,
            store,
            engine: CommitEngine::new(4),
            adapter,
        }
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }

    fn sym(&self, path: &str, display: &str) -> SymbolVersion {
        let head = self.head();
        head.live_symbols()
            .map(|(_, sv)| sv)
            .find(|sv| {
                sv.display_name == display
                    && head
                        .containers
                        .get(&sv.container_id)
                        .is_some_and(|c| c.path_meta == path)
            })
            .cloned()
            .unwrap_or_else(|| panic!("no symbol `{display}` in `{path}`"))
    }

    fn begin(&mut self, agent: &str) -> TxId {
        self.engine
            .begin_tx(&mut self.store, agent, "main")
            .unwrap()
    }

    fn stage(&mut self, tx: TxId, path: &str, display: &str, from: &str, to: &str) {
        let mut sv = self.sym(path, display);
        assert!(
            sv.body.contains(from),
            "`{from}` not in {display}: {}",
            sv.body
        );
        sv.body = sv.body.replacen(from, to, 1);
        sv.rehash();
        self.engine
            .stage_write(&self.store, self.adapter.as_ref(), tx, sv, BTreeSet::new())
            .unwrap();
    }

    fn commit(&mut self, tx: TxId) -> Result<(), Vec<Diagnostic>> {
        match self
            .engine
            .commit(&mut self.store, self.adapter.as_ref(), tx)
        {
            Ok(_) => Ok(()),
            Err(CommitError::ValidationFailed(d)) => {
                let _ = self.engine.abort(&mut self.store, tx);
                Err(d)
            }
            Err(e) => panic!("unexpected commit error: {e}"),
        }
    }

    /// One-shot tx replacing `from` with `to` in one section.
    fn edit(
        &mut self,
        path: &str,
        display: &str,
        from: &str,
        to: &str,
    ) -> Result<(), Vec<Diagnostic>> {
        let tx = self.begin("agent");
        self.stage(tx, path, display, from, to);
        self.commit(tx)
    }

    fn projected(&self, path: &str) -> String {
        let head = self.head();
        let cid = head
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap()
            .container_id
            .clone();
        self.adapter.project_container(&head, &cid).unwrap().files[path].clone()
    }
}

fn mentions(diags: &[Diagnostic], needle: &str) -> bool {
    diags.iter().any(|d| d.message.contains(needle))
}

// ─── Tests ──────────────────────────────────────────────────────────────────────────────────

#[test]
fn imports_lossless_with_cross_doc_and_doc_to_code_edges() {
    let repo = Repo::new("edges", LinkRatchet::BaselineDelta);
    for (path, text) in [
        ("a.md", A_MD),
        ("b.md", B_MD),
        ("c.md", C_MD),
        (".cursor/rules/rust.mdc", RULE_MDC),
    ] {
        assert_eq!(
            repo.projected(path),
            text,
            "byte-for-byte round trip of {path}"
        );
    }
    let usage = repo.sym("a.md", "Usage");
    let old = repo.sym("b.md", "Old Heading");
    let guide = repo.sym("a.md", "Guide");
    assert_eq!(usage.kind, "section");
    assert_eq!(usage.namespace, "a.md > Guide");
    assert_eq!(old.contract.surface, "h2 #old-heading");
    assert_eq!(
        usage.doc,
        "See the API and top. Uses CommitEngine and TxHandle; source in commit.rs."
    );
    let refs: BTreeSet<&str> = usage.refs.iter().map(|e| e.to.as_str()).collect();
    assert!(
        refs.contains(old.symbol_id.as_str()),
        "a.md -> b.md#old-heading: {refs:?}"
    );
    assert!(
        refs.contains(guide.symbol_id.as_str()),
        "local #guide: {refs:?}"
    );
    assert!(
        refs.contains("sym_commit_engine"),
        "unique backtick mention: {refs:?}"
    );
    assert!(
        !refs.contains("sym_tx_handle") && !refs.contains("sym_other_tx_handle"),
        "ambiguous stays soft"
    );
    assert!(usage.refs.iter().all(|e| e.kind == EdgeKind::DocLink));
    // The legacy broken link is recorded as this section's baseline; the file link resolves to
    // the linked file's first symbol (independently of any backtick mention).
    let notes = repo.sym("a.md", "Notes");
    assert!(
        notes
            .refs
            .iter()
            .any(|e| e.to == "sym_other_tx_handle" && e.kind == EdgeKind::DocLink)
    );
    assert!(notes.refs.contains(&DependencyEdge {
        to: "md-broken-link:./missing.md".into(),
        kind: EdgeKind::Unresolved
    }));
    // `callers` (store reverse lookup) of the code symbols lists the doc sections.
    let head_id = repo.store.head_snapshot("main").unwrap().0.snapshot_id;
    let callers = repo
        .store
        .reverse_callers_in_snapshot(&head_id, "sym_commit_engine")
        .unwrap();
    let rule = repo.sym(".cursor/rules/rust.mdc", "Rust rules");
    assert!(
        callers.contains(&usage.symbol_id) && callers.contains(&rule.symbol_id),
        "{callers:?}"
    );
    // The `.mdc` frontmatter is searchable by description and globs.
    let fm = repo.sym(".cursor/rules/rust.mdc", "frontmatter");
    assert_eq!(fm.doc, "Rust style rules (globs: src/**/*.rs)");
    assert!(
        fm.contract.surface.contains("globs: src/**/*.rs")
            && fm.contract.surface.contains("alwaysApply: false")
    );
    assert!(
        repo.head()
            .live_symbols()
            .all(|(_, sv)| sv.language != LANGUAGE || sv.visibility == "public")
    );
}

#[test]
fn heading_rename_breaking_a_cross_doc_link_is_rejected_until_fixed() {
    let mut repo = Repo::new("rename", LinkRatchet::BaselineDelta);
    let usage = repo.sym("a.md", "Usage").symbol_id;
    let err = repo
        .edit("b.md", "Old Heading", "## Old Heading", "## New Heading")
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == usage && d.message.contains("#old-heading") && d.line == 3),
        "{err:#?}"
    );
    assert!(
        err.iter().any(|d| d
            .suggestion
            .as_deref()
            .unwrap_or_default()
            .contains("b.md#new-heading")),
        "{err:#?}"
    );
    // Rename + caller fix in ONE tx lands.
    let tx = repo.begin("agent");
    repo.stage(
        tx,
        "b.md",
        "Old Heading",
        "## Old Heading",
        "## New Heading",
    );
    repo.stage(tx, "a.md", "Usage", "b.md#old-heading", "b.md#new-heading");
    repo.commit(tx).unwrap();
    assert!(repo.projected("a.md").contains("(./b.md#new-heading)"));
    assert_eq!(
        repo.sym("b.md", "Old Heading").contract.surface,
        "h2 #new-heading"
    );
    // Deleting the linked section is caught too.
    let target = repo.sym("b.md", "Old Heading");
    let tx = repo.begin("agent");
    repo.engine
        .stage_write(
            &repo.store,
            repo.adapter.as_ref(),
            tx,
            target.deleted(),
            BTreeSet::new(),
        )
        .unwrap();
    let err = repo.commit(tx).unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == usage && d.message.contains("new-heading")),
        "{err:#?}"
    );
}

#[test]
fn rename_symbol_body_rewrites_heading_and_caller_anchors() {
    let repo = Repo::new("renamebody", LinkRatchet::BaselineDelta);
    let def = repo.sym("b.md", "Old Heading");
    let (body, n) = repo
        .adapter
        .rename_symbol_body(LANGUAGE, &def.body, "Old Heading", "New Heading", true)
        .unwrap();
    assert_eq!((body.as_str(), n), ("## New Heading\n\nContent.\n", 1));
    let caller = repo.sym("a.md", "Usage");
    let (body, n) = repo
        .adapter
        .rename_symbol_body(LANGUAGE, &caller.body, "Old Heading", "New Heading", false)
        .unwrap();
    assert!(body.contains("./b.md#new-heading") && n == 1, "{body}");
    let (body, n) = repo
        .adapter
        .rename_symbol_body(LANGUAGE, &caller.body, "CommitEngine", "Engine", false)
        .unwrap();
    assert!(body.contains("`Engine`") && n == 1, "{body}");
}

#[test]
fn deleting_a_mentioned_code_symbol_stays_soft() {
    let mut repo = Repo::new("softdelete", LinkRatchet::BaselineDelta);
    let head = repo.head();
    let code = head.symbols["sym_commit_engine"].clone();
    let tx = repo.begin("agent");
    repo.engine
        .stage_write(
            &repo.store,
            repo.adapter.as_ref(),
            tx,
            code.deleted(),
            BTreeSet::new(),
        )
        .unwrap();
    repo.commit(tx)
        .expect("prose mentions never block a code delete");
    let usage = repo.sym("a.md", "Usage");
    assert!(
        usage.refs.iter().all(|e| e.to != "sym_commit_engine"),
        "edge dropped: {:?}",
        usage.refs
    );
    // A later doc edit (and a new section insert) in the same file still lands.
    repo.edit("a.md", "Usage", "Uses ", "It uses ").unwrap();
    let parsed = repo
        .adapter
        .parse_symbol_in_language(LANGUAGE, "## Extra\n\nMore.\n\n")
        .unwrap();
    assert!(parsed.ok);
    let mut sv = repo.sym("a.md", "Usage");
    sv.symbol_id = "sym_md_a_md__extra".into();
    sv.display_name = parsed.display_name.unwrap();
    sv.body = "## Extra\n\nMore.\n\n".into();
    sv.refs.clear();
    sv.order_rank += 1;
    sv.rehash();
    let tx = repo.begin("agent");
    repo.engine
        .stage_create_symbol(&repo.store, repo.adapter.as_ref(), tx, sv, None)
        .unwrap();
    repo.commit(tx).unwrap();
    let text = repo.projected("a.md");
    assert!(
        text.contains("source in [commit.rs](src/commit.rs).\n\n## Extra\n\nMore.\n\n## Notes\n"),
        "{text}"
    );
}

#[test]
fn links_to_unimported_disk_files_never_become_dangling_edges() {
    let mut repo = Repo::new("ignored", LinkRatchet::BaselineDelta);
    assert!(
        repo.head()
            .containers
            .values()
            .all(|c| c.path_meta != "ignored.md")
    );
    let e = repo.sym("e.md", "E");
    assert!(e.refs.contains(&DependencyEdge {
        to: format!(
            "{}./ignored.md#x",
            sace_adapter_md::OFF_SNAPSHOT_LINK_PREFIX
        ),
        kind: EdgeKind::Unresolved
    }));
    repo.edit("e.md", "E", "See ", "Please see ").unwrap();
    let err = repo
        .edit("e.md", "E", "ignored.md#x", "ignored.md#nope")
        .unwrap_err();
    assert!(
        mentions(&err, "no heading `#nope` in `ignored.md`"),
        "{err:#?}"
    );
}

#[test]
fn code_only_change_is_never_rejected_for_an_untouched_doc() {
    let mut repo = Repo::new("codeonly", LinkRatchet::TouchedSection);
    let d = repo.sym("d.md", "D");
    assert!(d.refs.iter().any(|e| e.to == "sym_commit_engine"));
    let mut code = repo.head().symbols["sym_commit_engine"].clone();
    code.body = "pub struct CommitEngine { x: u8 }\n".into();
    code.rehash();
    let tx = repo.begin("agent");
    repo.engine
        .stage_write_with_contract(
            &repo.store,
            repo.adapter.as_ref(),
            tx,
            code,
            BTreeSet::new(),
            Some(Contract::new("rust", "struct CommitEngine { x: u8 }")),
        )
        .unwrap();
    repo.commit(tx)
        .expect("d.md's legacy broken link must not block a code-only tx");
}

#[test]
fn concurrent_edits_to_two_sections_of_one_file_both_land() {
    let mut repo = Repo::new("concurrent", LinkRatchet::BaselineDelta);
    let t1 = repo.begin("agent-1");
    let t2 = repo.begin("agent-2");
    repo.stage(t1, "a.md", "Usage", "Uses ", "Agent one: uses ");
    repo.stage(t2, "a.md", "Notes", "Legacy", "Agent two: legacy");
    repo.commit(t1).unwrap();
    repo.commit(t2).unwrap();
    let text = repo.projected("a.md");
    assert!(
        text.contains("Agent one: uses `CommitEngine`")
            && text.contains("Agent two: legacy [dead]"),
        "{text}"
    );
    assert_eq!(
        text.len(),
        A_MD.len() + "Agent one: ".len() + "Agent two: l".len() - 1
    );
}

#[test]
fn section_edits_must_keep_one_heading_per_symbol() {
    let mut repo = Repo::new("structure", LinkRatchet::BaselineDelta);
    let err = repo
        .edit("c.md", "A", "Text a.\n", "Text a.\n\n### Sneaky\n\nx\n")
        .unwrap_err();
    assert!(
        mentions(&err, "another heading `### Sneaky`") && err[0].line == 5,
        "{err:#?}"
    );
    let err = repo
        .edit("c.md", "A", "Text a.\n\n", "Text a.")
        .unwrap_err();
    assert!(mentions(&err, "must end with a newline"), "{err:#?}");
    let err = repo
        .edit("c.md", "A", "Text a.\n", "```\nopen fence\n")
        .unwrap_err();
    assert!(mentions(&err, "unclosed code fence"), "{err:#?}");
    let err = repo.edit("c.md", "A", "## A\n", "plain\n").unwrap_err();
    assert!(mentions(&err, "must start with an ATX heading"), "{err:#?}");
}

#[test]
fn mdc_frontmatter_is_validated_at_the_exact_line() {
    let mut repo = Repo::new("mdc", LinkRatchet::BaselineDelta);
    let p = ".cursor/rules/rust.mdc";
    let err = repo
        .edit(p, "frontmatter", "alwaysApply: false", "alwaysApply: maybe")
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.line == 4 && d.message.contains("`alwaysApply` must be a boolean")),
        "{err:#?}"
    );
    let err = repo
        .edit(
            p,
            "frontmatter",
            "globs: src/**/*.rs\n",
            "globs:\n  nested: map\n",
        )
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.line == 3 && d.message.contains("`globs`")),
        "{err:#?}"
    );
    let err = repo
        .edit(p, "frontmatter", "description: Rust", "description Rust")
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.line == 2 && d.message.contains("expected `key: value`")),
        "{err:#?}"
    );
    let err = repo
        .edit(
            p,
            "frontmatter",
            "alwaysApply: false\n---\n",
            "alwaysApply: false\n",
        )
        .unwrap_err();
    assert!(mentions(&err, "is never closed"), "{err:#?}");
    repo.edit(p, "frontmatter", "alwaysApply: false", "alwaysApply: true")
        .unwrap();
    assert!(
        repo.sym(p, "frontmatter")
            .contract
            .surface
            .contains("alwaysApply: true")
    );
}

#[test]
fn baseline_delta_ratchet_allows_legacy_rejects_new_and_ratchets_down() {
    let mut repo = Repo::new("delta", LinkRatchet::BaselineDelta);
    // Untouched legacy broken link: unrelated edits land; edits of its own section too.
    repo.edit("c.md", "A", "Text a.", "Text a, edited.")
        .unwrap();
    repo.edit("c.md", "B", "Legacy", "Still legacy").unwrap();
    // A NEW broken link is rejected at its exact line.
    let err = repo
        .edit("c.md", "A", "Text a, edited.", "Text [x](./nope.md#y).")
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.line == 3 && d.message.contains("newly broken link")),
        "{err:#?}"
    );
    let err = repo
        .edit(
            "c.md",
            "A",
            "Text a, edited.",
            "Text [x](#no-such-heading).",
        )
        .unwrap_err();
    assert!(
        err.iter().any(|d| d
            .suggestion
            .as_deref()
            .unwrap_or_default()
            .contains("did you mean")),
        "{err:#?}"
    );
    // Fixing the legacy link ratchets the baseline down: re-introducing it is now rejected.
    repo.edit("c.md", "B", "[dead](./gone.md)", "[alive](./a.md#usage)")
        .unwrap();
    assert!(
        repo.sym("c.md", "B")
            .refs
            .iter()
            .all(|e| e.kind != EdgeKind::Unresolved)
    );
    let err = repo
        .edit("c.md", "B", "[alive](./a.md#usage)", "[dead](./gone.md)")
        .unwrap_err();
    assert!(mentions(&err, "`./gone.md`"), "{err:#?}");
}

#[test]
fn touched_section_ratchet_checks_only_edited_sections() {
    let mut repo = Repo::new("touched", LinkRatchet::TouchedSection);
    repo.edit("c.md", "A", "Text a.", "Text a, edited.")
        .unwrap();
    let err = repo
        .edit("c.md", "B", "Legacy", "Edited legacy")
        .unwrap_err();
    assert!(
        mentions(&err, "ratchet: touched-section") && mentions(&err, "./gone.md"),
        "{err:#?}"
    );
    repo.edit("c.md", "B", "[dead](./gone.md)", "[fixed](./c.md#a)")
        .unwrap();
}

#[test]
fn strict_ratchet_rejects_any_broken_link_in_the_file() {
    let mut repo = Repo::new("strict", LinkRatchet::Strict);
    let b = repo.sym("c.md", "B").symbol_id;
    let err = repo
        .edit("c.md", "A", "Text a.", "Text a, edited.")
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == b && d.message.contains("ratchet: strict")),
        "{err:#?}"
    );
    // Other files are unaffected.
    repo.edit("b.md", "Old Heading", "Content.", "Content!")
        .unwrap();
}

#[test]
fn plain_router_routes_md_and_mdc_to_markdown() {
    let router = RouterAdapter::new().with(LANGUAGE, Box::new(MarkdownAdapter::new()));
    for p in [
        "README.md",
        "docs/ARCHITECTURE.md",
        ".cursor/rules/rust.mdc",
    ] {
        assert_eq!(
            router.language_for_path(p).as_deref(),
            Some(LANGUAGE),
            "{p}"
        );
    }
    assert_eq!(router.language_for_path("src/lib.rs"), None);
    let dir = fixture_dir("router");
    let snap = router
        .import_files(dir.to_str().unwrap(), &["a.md".into(), "b.md".into()])
        .unwrap();
    assert_eq!(snap.containers.len(), 2);
    assert!(snap.symbols.values().all(|s| s.language == LANGUAGE));
    let _ = fs::remove_dir_all(dir);
}

/// Every Markdown file of THIS repository (README, docs/ARCHITECTURE.md, adapters/*/README.md,
/// ...) round-trips byte-for-byte through import + projection.
#[test]
fn sace_repository_docs_round_trip_byte_for_byte() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = sace_host::canonical_plain(&root).unwrap();
    let md = MarkdownAdapter::new().with_repo_root(&root);
    let files = sace_adapter_md::discover(&root).unwrap();
    for must in ["README.md", "docs/ARCHITECTURE.md"] {
        assert!(files.iter().any(|f| f == must), "{must} discovered");
    }
    let snap = md.import_files(root.to_str().unwrap(), &files).unwrap();
    let mut checked = 0;
    for ctr in snap.containers.values() {
        let disk = fs::read_to_string(root.join(&ctr.path_meta)).unwrap();
        let projected = md.project_container(&snap, &ctr.container_id).unwrap();
        assert_eq!(
            projected.files[&ctr.path_meta], disk,
            "round trip of {}",
            ctr.path_meta
        );
        checked += 1;
    }
    assert!(checked >= 2);
    let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();
    // Imported docs validate against themselves (legacy broken links are baseline).
    md.validate_scoped(&snap, &all).unwrap();
    let arch = snap
        .symbols
        .values()
        .filter(|s| snap.containers[&s.container_id].path_meta == "docs/ARCHITECTURE.md")
        .count();
    assert!(arch > 3, "ARCHITECTURE.md has sections");
}

/// Issue #63 (Markdown): an agent adding a row to a section another agent concurrently extended
/// must never silently drop the other agent's row. `rebase_tx` fails closed with an explicit
/// `WriteConflict` (every time, the tx untouched) and `commit` refuses too.
#[test]
fn concurrent_edits_to_one_section_fail_rebase_closed_and_keep_head_rows() {
    let mut repo = Repo::new("samesection", LinkRatchet::BaselineDelta);
    let section = repo.sym("c.md", "A").symbol_id;
    let tx = repo.begin("adder");
    repo.stage(tx, "c.md", "A", "Text a.\n", "Text a.\n- row from adder\n");
    repo.edit("c.md", "A", "Text a.\n", "Text a.\n- row from other\n")
        .unwrap();
    for attempt in 0..2 {
        let err = repo
            .engine
            .rebase_tx(&mut repo.store, repo.adapter.as_ref(), tx)
            .expect_err("a concurrent edit of the same section must fail the rebase closed");
        assert_eq!(
            err,
            CommitError::WriteConflict(vec![section.clone()]),
            "attempt {attempt}"
        );
    }
    let err = repo
        .engine
        .commit(&mut repo.store, repo.adapter.as_ref(), tx)
        .expect_err("commit must not drop HEAD's concurrent row");
    assert!(matches!(err, CommitError::WriteConflict(_)), "{err}");
    let text = repo.projected("c.md");
    assert!(
        text.contains("Text a.\n- row from other\n") && !text.contains("row from adder"),
        "{text}"
    );
}

/// Issue #63 (Markdown): inserting a section before `Usage` re-ranks `Usage` (a rank-only write of
/// a sibling the inserter never edited). Another agent's concurrent edit of `Usage` must survive
/// the inserter's rebase and commit.
#[test]
fn mid_file_section_insert_keeps_concurrent_sibling_edits_across_rebase() {
    let mut repo = Repo::new("midinsert", LinkRatchet::BaselineDelta);
    let usage = repo.sym("a.md", "Usage");
    let body = "## Extra\n\nMore.\n\n";
    let parsed = repo
        .adapter
        .parse_symbol_in_language(LANGUAGE, body)
        .unwrap();
    let mut sv = usage.clone();
    sv.symbol_id = "sym_md_a_md__extra".into();
    sv.display_name = parsed.display_name.unwrap();
    sv.body = body.into();
    sv.refs.clear();
    sv.rehash();
    let tx = repo.begin("inserter");
    repo.engine
        .stage_create_symbol_placed(
            &repo.store,
            repo.adapter.as_ref(),
            tx,
            sv,
            None,
            &sace_engine::commit::SymbolPlacement::Before(usage.symbol_id.clone()),
        )
        .unwrap();
    let staged_usage = repo.engine.active_tx(tx).unwrap().writes[&usage.symbol_id].clone();
    assert!(
        staged_usage.order_rank > usage.order_rank && staged_usage.body == usage.body,
        "the insert must stage a rank-only re-rank of `Usage`"
    );

    repo.edit("a.md", "Usage", "Uses ", "Concurrent row. Uses ")
        .unwrap();
    let report = repo
        .engine
        .rebase_tx(&mut repo.store, repo.adapter.as_ref(), tx)
        .expect("a rank-only re-rank never fails the rebase");
    assert!(report.conflicting_symbols.is_empty(), "{report:?}");
    repo.commit(tx).unwrap();

    let text = repo.projected("a.md");
    assert!(
        text.contains("## Extra\n\nMore.\n\n## Usage\n"),
        "the new section sits right before Usage: {text}"
    );
    assert!(
        text.contains("Concurrent row. Uses `CommitEngine`"),
        "the inserter's commit reverted HEAD's concurrent Usage edit: {text}"
    );
}
