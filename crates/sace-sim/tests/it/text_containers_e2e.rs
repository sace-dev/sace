//! Issue #3 end-to-end: plain-text containers (custom DSLs) living next to Rust in ONE polyglot
//! SACE graph, driven through the in-process `sace-sgp` `SgpServer` over a persistent
//! `SqliteStore` and the real `sace-git` surgical exporter.
//!
//! The text-DSL files (`flow.txt`, `template.tmpl`, `flake.nix`, a BOM + CRLF `notes.txt`) are
//! owned by the REAL built-in [`TextAdapter`] (`sace-adapter-text`), registered exactly as
//! `--adapter text=builtin:.txt,.tmpl,.nix` registers it: as the production [`RouterAdapter`]'s
//! FALLBACK route. Rust (`.rs`) is served by a tiny hermetic test-local [`BlockAdapter`] (one
//! symbol per blank-line-separated block, byte-exact projection), so no sidecar is spawned.
//!
//! 1. Importing a mixed Rust + text-DSL repo: every text file becomes ONE whole-file `document`
//!    symbol that round-trips byte-exactly (BOM, CRLF, missing final newline), binary files
//!    (also ones carrying a text extension) are skipped without error, and an incremental
//!    `import_files` over a list that names binaries matches the full import.
//! 2. ONE transaction edits a Rust symbol AND `flow.txt` atomically (a staged `flow.txt` body the
//!    text adapter rejects fails the whole commit, HEAD untouched), then surgical `export_git`
//!    writes exactly those two files with a byte-exact, minimal diff and never touches the
//!    binaries.
//! 3. `run_tests` with real `cargo test` on the base ref and the staged tx: every run builds
//!    into the same warm, persistent `CARGO_TARGET_DIR` outside `repo_root`, binaries reach the
//!    sandbox byte-exactly, and `repo_root` stays bit-for-bit immutable.

use crate::authoring_and_tests_e2e::{tree_digest, unique_tmp, write_files};
use sace_adapter_text::{DOCUMENT_KIND, DOCUMENT_NAME, TextAdapter};
use sace_engine::slice::{GENERATED_BANNER_MARKER, text_changed_containers};
use sace_engine::{
    CompatClass, LanguageAdapter, ObjectStore, ParsedSymbol, RouterAdapter, SoundnessMode,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot,
    SymbolId, SymbolMapEntry, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Test-local Rust block adapter: one symbol per blank-line-separated block of a canonical file
/// (blocks joined by exactly one blank line, one trailing `\n`), so projection is byte-exact.
#[derive(Debug)]
pub(crate) struct BlockAdapter {
    lang: &'static str,
    exts: &'static [&'static str],
}

impl BlockAdapter {
    pub(crate) const RUST: Self = Self {
        lang: "rust",
        exts: &["rs"],
    };

    fn owns(&self, rel: &str) -> bool {
        let file = rel.rsplit('/').next().unwrap_or(rel);
        file.rsplit_once('.')
            .is_some_and(|(_, ext)| self.exts.contains(&ext))
    }

    /// `(kind, namespace, display_name, contract surface)` of one block.
    fn describe(block: &str) -> Option<(String, String, String, String)> {
        block.lines().find_map(rust_decl)
    }

    fn doc_of(block: &str) -> String {
        block
            .lines()
            .map_while(|l| l.trim_start().strip_prefix("///"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Why `body` cannot be one canonical block of this language (`None`: it can).
    fn block_error(&self, body: &str) -> Option<String> {
        if body.trim().is_empty() {
            return Some("empty block".into());
        }
        if body.contains('\0') || body.contains('\r') {
            return Some("NUL / CR bytes are not allowed in a text block".into());
        }
        if body.contains("\n\n") || body.starts_with('\n') || body.ends_with('\n') {
            return Some("a block may not contain or end with a blank line".into());
        }
        if Self::describe(body).is_none() {
            return Some(format!("no {} declaration in block", self.lang));
        }
        if body.matches('{').count() != body.matches('}').count() {
            return Some("unbalanced braces".into());
        }
        None
    }

    /// Text files of this route under `root`, sorted (skips `.git` / `target`).
    fn discover(&self, root: &Path) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().to_string();
                if meta.is_dir() && name != ".git" && name != "target" {
                    stack.push(path);
                } else if meta.is_file()
                    && let Ok(rel) = path.strip_prefix(root)
                {
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    if self.owns(&rel) {
                        out.push(rel);
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn import_paths(&self, root: &Path, rels: &[String]) -> Result<Snapshot, String> {
        let mut snap = Snapshot::default();
        let mut rels: Vec<&String> = rels.iter().filter(|r| self.owns(r)).collect();
        rels.sort();
        rels.dedup();
        for rel in rels {
            let bytes = match fs::read(root.join(rel)) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("cannot read `{rel}`: {e}")),
            };
            // Binary: NUL bytes or not UTF-8 — skipped, never an import error.
            if bytes.contains(&0) {
                continue;
            }
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let blocks = split_blocks(&text).map_err(|e| format!("`{rel}`: {e}"))?;
            let cid = format!("ctr_{}", slug(rel));
            let mut ctr = Container::new(cid.clone(), self.lang, "module", rel.clone(), true);
            let mut names: BTreeSet<String> = BTreeSet::new();
            let mut line = 1_u32;
            for (i, block) in blocks.iter().enumerate() {
                let (kind, namespace, mut name, surface) = Self::describe(block)
                    .ok_or_else(|| format!("`{rel}`: block {i} has no declaration"))?;
                if !names.insert(name.clone()) {
                    name = format!("{name}#{i}");
                    names.insert(name.clone());
                }
                let sid = format!("sym_{}_{}__{}", self.lang, slug(rel), slug(&name));
                let mut sv = SymbolVersion {
                    symbol_id: sid.clone(),
                    alive: true,
                    language: self.lang.to_string(),
                    kind,
                    display_name: name,
                    namespace,
                    container_id: cid.clone(),
                    parent_id: None,
                    visibility: "public".to_string(),
                    body: (*block).to_string(),
                    doc: Self::doc_of(block),
                    contract: Contract::new(self.lang, surface),
                    refs: BTreeSet::new(),
                    order_rank: (u64::try_from(i).unwrap() + 1) * 1024,
                    body_hash: String::new(),
                    version_hash: String::new(),
                    body_commit: String::new(),
                    meta_commit: String::new(),
                    last_commit: String::new(),
                    sym_ver: 0,
                    source_line: Some(line),
                };
                sv.rehash();
                line += u32::try_from(block.lines().count()).unwrap() + 1;
                ctr.members.push(sid.clone());
                snap.symbols.insert(sid, sv);
            }
            ctr.rehash();
            snap.containers.insert(cid, ctr);
        }
        snap.compute_id();
        Ok(snap)
    }
}

/// `(kind, namespace, name, signature)` of a Rust declaration line (attributes, comments and
/// visibility skipped).
fn rust_decl(line: &str) -> Option<(String, String, String, String)> {
    let t = line.trim();
    if t.is_empty() || t.starts_with("//") || t.starts_with("#[") || t.starts_with("#![") {
        return None;
    }
    let rest = t
        .strip_prefix("pub(crate) ")
        .or_else(|| t.strip_prefix("pub "))
        .unwrap_or(t);
    let table = [
        ("fn ", "function", "value"),
        ("struct ", "struct", "type"),
        ("enum ", "enum", "type"),
        ("trait ", "trait", "type"),
        ("mod ", "mod", "type"),
        ("type ", "type", "type"),
        ("const ", "const", "value"),
        ("static ", "static", "value"),
    ];
    let (kw, kind, ns) = table.iter().find(|(kw, _, _)| rest.starts_with(kw))?;
    let name: String = rest[kw.len()..]
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        return None;
    }
    let signature = t.trim_end_matches('{').trim_end_matches(';').trim_end();
    Some((
        (*kind).to_string(),
        (*ns).to_string(),
        name,
        signature.to_string(),
    ))
}

/// Blocks of a canonical file: exactly one blank line between blocks, one trailing `\n`.
fn split_blocks(text: &str) -> Result<Vec<&str>, String> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if text.contains('\r') {
        return Err("CRLF line endings are not canonical".into());
    }
    let inner = text.strip_suffix('\n').ok_or("missing trailing newline")?;
    let blocks: Vec<&str> = inner.split("\n\n").collect();
    if blocks
        .iter()
        .any(|b| b.trim().is_empty() || b.starts_with('\n') || b.ends_with('\n'))
    {
        return Err("blocks must be separated by exactly one blank line".into());
    }
    Ok(blocks)
}

fn slug(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Live members of `cid` in projection order `(order_rank, symbol_id)`.
fn live_members<'s>(snap: &'s Snapshot, cid: &str) -> Vec<&'s SymbolVersion> {
    let mut out: Vec<&SymbolVersion> = snap
        .containers
        .get(cid)
        .map(|c| {
            c.members
                .iter()
                .filter_map(|id| snap.symbols.get(id))
                .filter(|sv| sv.alive && sv.container_id == cid)
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    out.dedup_by(|a, b| a.symbol_id == b.symbol_id);
    out
}

impl LanguageAdapter for BlockAdapter {
    fn language(&self) -> &str {
        self.lang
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
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let diags: Vec<Diagnostic> = to_check
            .iter()
            .filter_map(|id| snapshot.symbols.get(id))
            .filter(|sv| sv.alive)
            .filter_map(|sv| {
                let message = if sv.language == self.lang {
                    self.block_error(&sv.body)?
                } else {
                    "foreign language leaked into child".to_string()
                };
                Some(Diagnostic {
                    symbol_id: sv.symbol_id.clone(),
                    line: 1,
                    message,
                    suggestion: Some("keep one declaration per blank-line-free block".into()),
                })
            })
            .collect();
        if diags.is_empty() { Ok(()) } else { Err(diags) }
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
        let mut text = String::new();
        let mut map = Vec::new();
        let mut line = 1_u32;
        for (i, sv) in live_members(snapshot, container_id).into_iter().enumerate() {
            if i > 0 {
                text.push_str("\n\n");
                line += 1;
            }
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: line,
            });
            line += u32::try_from(sv.body.lines().count()).unwrap_or(0);
        }
        if !text.is_empty() {
            text.push('\n');
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    fn analyze_symbol(
        &self,
        _overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let surface = Self::describe(&symbol.body).map_or_else(|| symbol.body.clone(), |d| d.3);
        Ok((BTreeSet::new(), Contract::new(self.lang, surface)))
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let Some((kind, namespace, name, surface)) = Self::describe(body) else {
            return Ok(ParsedSymbol::default());
        };
        Ok(ParsedSymbol {
            ok: self.block_error(body).is_none(),
            kind: Some(kind),
            namespace: Some(namespace),
            display_name: Some(name),
            visibility: Some("public".into()),
            contract: Some(Contract::new(self.lang, surface)),
            doc: Some(Self::doc_of(body)),
            syntax_error: None,
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let root = Path::new(repo_root);
        self.import_paths(root, &self.discover(root)?)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        self.import_paths(Path::new(repo_root), rel_paths)
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        self.owns(path).then(|| self.lang.to_string())
    }
}

/// Production polyglot router: the Rust route plus the REAL `sace-adapter-text` built-in as the
/// fallback, exactly as `--adapter text=builtin:.txt,.tmpl,.nix` wires it.
pub(crate) fn router() -> RouterAdapter {
    let program = "builtin:.txt".to_string();
    let args = [".tmpl".to_string(), ".nix".to_string()];
    let text = TextAdapter::from_builtin_command(&program, &args)
        .expect("`builtin:` selects the in-process text adapter")
        .expect("valid text patterns");
    RouterAdapter::new()
        .with("rust", Box::new(BlockAdapter::RUST))
        .with_fallback(sace_adapter_text::LANGUAGE, Box::new(text))
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// Fixture: a mixed Rust + text-DSL crate with binary assets
// ─────────────────────────────────────────────────────────────────────────────────────────
const CARGO_TOML: &str = "[package]
name = \"textdsl\"
version = \"0.1.0\"
edition = \"2021\"

[lib]
path = \"src/lib.rs\"
";

const LIB_RS: &str = r#"/// Number of `step` lines the pipeline in `flow.txt` declares.
pub fn step_count() -> usize {
    3
}

/// Step names of a flow DSL document, in order.
pub fn steps(flow: &str) -> Vec<&str> {
    flow.lines()
        .filter_map(|l| l.trim().strip_prefix("step "))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flow_matches_step_count() {
        let target = std::env::var("CARGO_TARGET_DIR").unwrap_or_default();
        let exe = std::env::current_exe().unwrap();
        println!("SACE_E2E_TARGET_DIR={target}");
        println!("SACE_E2E_TEST_EXE={}", exe.display());
        let logo = include_bytes!("../assets/logo.png");
        assert_eq!(&logo[..8], b"\x89PNG\r\n\x1a\n", "binary asset corrupted");
        assert!(include_bytes!("../assets/blob.tmpl").contains(&0), "binary template corrupted");
        let flow = include_str!("../flow.txt");
        assert_eq!(steps(flow).len(), step_count(), "flow.txt and step_count() disagree");
    }
}
"#;

const FLOW_TXT: &str = "pipeline release
owner: platform-team

steps:
  step build
  step test
  step ship

on failure:
  notify #oncall
  retry 2
";

const TEMPLATE_TMPL: &str = r#"{{ define "release-notes" }}
Release {{ .Version }} ships {{ len .Steps }} steps.
{{ end }}

{{ define "footer" }}
-- generated by flow {{ .Pipeline }}
{{ end }}
"#;

const FLAKE_NIX: &str = r#"{
  description = "textdsl dev shell";
  outputs = { self, nixpkgs }: {
    devShells.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.mkShell { };
  };
}
"#;

/// A real PNG signature followed by NUL / 0xFF bytes.
const LOGO_PNG: &[u8] =
    b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89\xff\xfe";

/// Binary payload behind a TEXT-DSL extension: must be skipped, not imported or rejected.
const BLOB_TMPL: &[u8] = b"{{ define \"x\" }}\0\xff\xfe binary payload \x00\x01\n";

/// Latin-1 (not UTF-8, no NUL) behind a `.txt` extension.
const LEGACY_TXT: &[u8] = b"caf\xe9 au lait\n";

const DATA_BIN: &[u8] = b"\x00\x01\x02\x03\xfa\xfb\xfc\xfd\xfe\xff";

const BINARIES: &[(&str, &[u8])] = &[
    ("assets/logo.png", LOGO_PNG),
    ("assets/blob.tmpl", BLOB_TMPL),
    ("assets/legacy.txt", LEGACY_TXT),
    ("data.bin", DATA_BIN),
];

/// UTF-8 BOM, CRLF line endings and no final newline: must survive import / export verbatim.
const NOTES_TXT: &str = "\u{feff}release notes\r\n\r\n- lint step\r\n- no trailing newline";

const TEXT_FILES: &[(&str, &str)] = &[
    ("src/lib.rs", LIB_RS),
    ("flow.txt", FLOW_TXT),
    ("notes.txt", NOTES_TXT),
    ("template.tmpl", TEMPLATE_TMPL),
    ("flake.nix", FLAKE_NIX),
];

fn flow_after() -> String {
    FLOW_TXT.replace("  step build\n", "  step build\n  step lint\n")
}

fn lib_after() -> String {
    LIB_RS.replace("usize {\n    3\n}", "usize {\n    4\n}")
}

const STEP_COUNT_AFTER: &str = "/// Number of `step` lines the pipeline in `flow.txt` declares.
pub fn step_count() -> usize {
    4
}";

fn write_fixture(tag: &str) -> PathBuf {
    let repo = unique_tmp(&format!("textctr_{tag}"));
    write_files(&repo, &[("Cargo.toml", CARGO_TOML)]);
    write_files(&repo, TEXT_FILES);
    for (rel, bytes) in BINARIES {
        let p = repo.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }
    repo
}

/// Run git hermetically (no global hooks, no signing, fixed identity).
fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn git_init(repo: &Path) {
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.name", "SACE Test"]);
    git(repo, &["config", "user.email", "sace-test@localhost"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    git(repo, &["config", "core.hooksPath", "/dev/null"]);
    git(repo, &["config", "core.autocrlf", "false"]);
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "base"]);
}

fn sym<'s>(snap: &'s Snapshot, path: &str, name: &str) -> &'s SymbolVersion {
    snap.live_symbols()
        .map(|(_, sv)| sv)
        .find(|sv| {
            sv.display_name == name
                && snap
                    .containers
                    .get(&sv.container_id)
                    .is_some_and(|c| c.path_meta == path)
        })
        .unwrap_or_else(|| panic!("no live symbol `{name}` in `{path}`"))
}

fn ctr_id(snap: &Snapshot, path: &str) -> ContainerId {
    snap.containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap_or_else(|| panic!("no container at `{path}`"))
        .container_id
        .clone()
}

fn call(
    server: &mut SgpServer,
    store: &mut SqliteStore,
    adapter: &dyn LanguageAdapter,
    tool: &str,
    params: Value,
) -> (bool, Value) {
    let resp = server.handle(
        store,
        adapter,
        &ToolRequest {
            session_id: "text-e2e".into(),
            tool: tool.into(),
            params,
        },
    );
    (resp.ok, resp.result)
}

fn ok(
    server: &mut SgpServer,
    store: &mut SqliteStore,
    adapter: &dyn LanguageAdapter,
    tool: &str,
    params: Value,
) -> Value {
    let (ok, r) = call(server, store, adapter, tool, params);
    assert!(ok, "tool `{tool}` failed: {r:#}");
    r
}

fn open_store(tag: &str) -> SqliteStore {
    let dir = unique_tmp(&format!("textctr_{tag}_db"));
    SqliteStore::open(dir.join("sace.db"), 8).expect("open sqlite store")
}

fn live_body_hashes(snap: &Snapshot) -> BTreeMap<SymbolId, String> {
    snap.live_symbols()
        .map(|(id, sv)| (id.clone(), sv.body_hash.clone()))
        .collect()
}

fn sorted_lines(s: &str) -> Vec<String> {
    let mut v: Vec<String> = s.lines().map(|l| l.trim().to_string()).collect();
    v.retain(|l| !l.is_empty());
    v.sort();
    v
}

fn json_set(v: &Value) -> BTreeSet<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("expected an array, got {v}"))
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

fn assert_binaries_intact(repo: &Path, ctx: &str) {
    for (rel, bytes) in BINARIES {
        assert_eq!(
            fs::read(repo.join(rel)).unwrap(),
            *bytes,
            "{ctx}: binary `{rel}` changed"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 1. Import: byte-exact text containers, binaries skipped without error
// ─────────────────────────────────────────────────────────────────────────────────────────
#[test]
fn text_containers_import_mixed_repo_byte_exact_and_skip_binaries() {
    let repo = write_fixture("import");
    let adapter = router();
    let snap = adapter
        .import_repo(repo.to_str().unwrap())
        .expect("mixed Rust + text-DSL import must not fail on binary files");

    // Exactly the five text containers, each in its own language; no binary, no Cargo.toml.
    let paths: BTreeMap<&str, &str> = snap
        .containers
        .values()
        .map(|c| (c.path_meta.as_str(), c.language.as_str()))
        .collect();
    assert_eq!(
        paths,
        BTreeMap::from([
            ("flake.nix", "text"),
            ("flow.txt", "text"),
            ("notes.txt", "text"),
            ("src/lib.rs", "rust"),
            ("template.tmpl", "text"),
        ]),
        "binary / non-UTF-8 files must be skipped"
    );
    for (rel, _) in BINARIES {
        let ext = Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default();
        assert_eq!(
            adapter.language_for_path(rel).is_some(),
            ["tmpl", "txt"].contains(&ext),
            "`{rel}`: only text-DSL extensions are routed (and then skipped as binary)"
        );
    }

    // Rust: one symbol per block. Text: ONE whole-file `document` symbol holding the exact bytes.
    let names = |path: &str| -> Vec<String> {
        live_members(&snap, &ctr_id(&snap, path))
            .iter()
            .map(|sv| sv.display_name.clone())
            .collect()
    };
    assert_eq!(names("src/lib.rs"), ["step_count", "steps", "tests"]);
    for (rel, text) in TEXT_FILES.iter().filter(|(rel, _)| *rel != "src/lib.rs") {
        assert_eq!(names(rel), [DOCUMENT_NAME], "`{rel}`");
        let doc = sym(&snap, rel, DOCUMENT_NAME);
        assert_eq!(doc.language, sace_adapter_text::LANGUAGE);
        assert_eq!(doc.kind, DOCUMENT_KIND);
        assert_eq!(
            doc.body, *text,
            "`{rel}`: body must be the file's exact bytes"
        );
    }
    assert_eq!(
        sym(&snap, "flow.txt", DOCUMENT_NAME).doc,
        "pipeline release"
    );
    assert_eq!(
        sym(&snap, "src/lib.rs", "step_count").contract.surface,
        "pub fn step_count() -> usize"
    );
    assert_eq!(
        sym(&snap, "src/lib.rs", "step_count").doc,
        "Number of `step` lines the pipeline in `flow.txt` declares."
    );

    // Byte-exact projection of every text container through the production router.
    for (rel, text) in TEXT_FILES {
        let proj = adapter
            .project_container(&snap, &ctr_id(&snap, rel))
            .unwrap();
        assert_eq!(
            proj.files.get(*rel).map(String::as_bytes),
            Some(text.as_bytes()),
            "`{rel}` must round-trip byte-exactly"
        );
        assert_eq!(fs::read(repo.join(rel)).unwrap(), text.as_bytes());
    }

    // Deterministic: a second import yields the identical snapshot.
    let again = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    assert_eq!(again.snapshot_id, snap.snapshot_id);

    // Incremental import over a list naming binaries (and a missing path): skipped, no error,
    // and ids / bodies identical to the full import.
    let partial = adapter
        .import_files(
            repo.to_str().unwrap(),
            &[
                "flow.txt".to_string(),
                "assets/blob.tmpl".to_string(),
                "assets/legacy.txt".to_string(),
                "assets/logo.png".to_string(),
                "data.bin".to_string(),
                "gone.txt".to_string(),
            ],
        )
        .expect("import_files must skip binaries without error");
    let partial_paths: Vec<&str> = partial
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(partial_paths, ["flow.txt"]);
    let flow_cid = ctr_id(&snap, "flow.txt");
    assert_eq!(partial.containers[&flow_cid], snap.containers[&flow_cid]);
    for (sid, sv) in &partial.symbols {
        assert_eq!(
            snap.symbols.get(sid),
            Some(sv),
            "partial import drifted on `{sid}`"
        );
    }

    // Importing never wrote anything.
    assert_binaries_intact(&repo, "[import]");
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 2. Atomic Rust + flow.txt edit, then surgical export_git
// ─────────────────────────────────────────────────────────────────────────────────────────
#[test]
fn text_containers_atomic_rust_and_flow_edit_surgical_export_minimal_diff() {
    let repo = write_fixture("atomic");
    git_init(&repo);
    let adapter = router();
    let base = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let mut store = open_store("atomic");
    let root_cid = store.ensure_root(base.clone(), "main").unwrap();
    let mut server = SgpServer::new(2, 16);
    let s = &mut server;
    let st = &mut store;

    let step_id = sym(&base, "src/lib.rs", "step_count").symbol_id.clone();
    let flow_id = sym(&base, "flow.txt", DOCUMENT_NAME).symbol_id.clone();

    // ONE tx: Rust edit + a flow.txt edit the text adapter rejects (binary NUL byte).
    let tx = ok(s, st, &adapter, "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    ok(
        s,
        st,
        &adapter,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": step_id, "body": STEP_COUNT_AFTER }),
    );
    let (_, staged_bad) = call(
        s,
        st,
        &adapter,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": flow_id, "body": format!("{}\0", flow_after()) }),
    );
    let (committed, rejected) = call(s, st, &adapter, "commit", json!({ "tx_id": tx }));
    assert!(
        !committed,
        "an invalid flow.txt block must reject the WHOLE commit: {rejected:#} (staged: {staged_bad:#})"
    );
    // All-or-nothing: HEAD unchanged, the Rust half invisible on main, tx kept alive.
    assert_eq!(st.get_ref("main").unwrap(), root_cid);
    let on_main = ok(
        s,
        st,
        &adapter,
        "read_symbol",
        json!({ "symbol_id": step_id }),
    );
    assert!(
        on_main.to_string().contains("usize {\\n    3\\n}"),
        "staged Rust edit leaked to main: {on_main:#}"
    );

    assert!(
        rejected.to_string().contains("binary content"),
        "the text adapter's diagnostic must surface: {rejected:#}"
    );

    // Fix the DSL file in the same tx and commit both together.
    ok(
        s,
        st,
        &adapter,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": flow_id, "body": flow_after() }),
    );
    let preview = ok(s, st, &adapter, "preview_tx", json!({ "tx_id": tx }));
    assert_eq!(preview["would_commit"], true, "{preview:#}");
    let diff = ok(
        s,
        st,
        &adapter,
        "diff_tx",
        json!({ "tx_id": tx, "context_lines": 0 }),
    );
    let unified = diff["unified_diff"].as_str().unwrap_or_default();
    for needle in ["flow.txt", "src/lib.rs", "+  step lint", "-    3", "+    4"] {
        assert!(
            unified.contains(needle),
            "diff_tx missing `{needle}`:\n{unified}"
        );
    }
    for untouched in ["template.tmpl", "flake.nix", "notes.txt"] {
        assert!(
            !unified.contains(untouched),
            "`{untouched}` in diff:\n{unified}"
        );
    }
    ok(
        s,
        st,
        &adapter,
        "commit",
        json!({ "tx_id": tx, "message": "flow: add lint step (rust + dsl, atomic)" }),
    );

    // Exactly one new commit on top of the root, touching exactly the two containers.
    let (head_commit, head) = st.head_snapshot("main").unwrap();
    assert_eq!(head_commit.parents, vec![root_cid.clone()]);
    let changed: BTreeSet<ContainerId> = text_changed_containers(&base, &head);
    assert_eq!(
        changed,
        BTreeSet::from([ctr_id(&base, "flow.txt"), ctr_id(&base, "src/lib.rs")])
    );

    // Surgical export straight into the Git working tree.
    let rep = ok(
        s,
        st,
        &adapter,
        "export_git",
        json!({ "out_dir": repo.to_str().unwrap(), "surgical": true, "base_ref": root_cid }),
    );
    let both = BTreeSet::from(["flow.txt".to_string(), "src/lib.rs".to_string()]);
    assert_eq!(json_set(&rep["files_written"]), both, "{rep:#}");
    assert_eq!(json_set(&rep["spliced"]), both, "{rep:#}");
    assert_eq!(rep["full_projection"], json!([]));
    assert_eq!(rep["files_deleted"], json!([]));

    // Minimal diff: only those two files, one inserted DSL line and one changed Rust line.
    assert_eq!(
        sorted_lines(&git(&repo, &["status", "--porcelain"])),
        ["M flow.txt", "M src/lib.rs"]
    );
    assert_eq!(
        sorted_lines(&git(&repo, &["diff", "--numstat"])),
        ["1\t0\tflow.txt", "1\t1\tsrc/lib.rs"]
    );
    // Byte-exact output; untouched DSL files and binaries bit-identical.
    assert_eq!(
        fs::read(repo.join("flow.txt")).unwrap(),
        flow_after().as_bytes()
    );
    assert_eq!(
        fs::read(repo.join("src/lib.rs")).unwrap(),
        lib_after().as_bytes()
    );
    assert_eq!(
        fs::read(repo.join("template.tmpl")).unwrap(),
        TEMPLATE_TMPL.as_bytes()
    );
    assert_eq!(
        fs::read(repo.join("flake.nix")).unwrap(),
        FLAKE_NIX.as_bytes()
    );
    assert_eq!(
        fs::read(repo.join("notes.txt")).unwrap(),
        NOTES_TXT.as_bytes()
    );
    assert_binaries_intact(&repo, "[surgical export]");
    for (rel, _) in TEXT_FILES {
        let text = fs::read_to_string(repo.join(rel)).unwrap();
        assert!(!text.contains(GENERATED_BANNER_MARKER), "banner in `{rel}`");
    }

    // Oracle: re-importing the exported tree reproduces HEAD's live bodies exactly.
    let oracle = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    assert_eq!(live_body_hashes(&oracle), live_body_hashes(&head));

    // Idempotent: exporting again against the new base writes nothing.
    git(&repo, &["commit", "-qam", "agent edit"]);
    let rerun = ok(
        s,
        st,
        &adapter,
        "export_git",
        json!({ "out_dir": repo.to_str().unwrap(), "surgical": true, "base_ref": head_commit.commit_id }),
    );
    assert_eq!(rerun["files_written"], json!([]), "{rerun:#}");
    assert_eq!(git(&repo, &["status", "--porcelain"]).trim(), "");
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 3. run_tests: warm CARGO_TARGET_DIR reuse, repo_root immutable
// ─────────────────────────────────────────────────────────────────────────────────────────
fn printed(report: &Value, key: &str) -> String {
    let stdout = report["stdout"].as_str().unwrap_or_default();
    stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix(key))
        .unwrap_or_else(|| panic!("`{key}` not printed: {report:#}"))
        .to_string()
}

fn cargo_test(
    s: &mut SgpServer,
    st: &mut SqliteStore,
    adapter: &dyn LanguageAdapter,
    tx: Option<u64>,
) -> Value {
    let mut params = json!({
        "command": "cargo",
        "args": ["test", "--offline", "--", "--nocapture"],
        "timeout_ms": 240_000,
    });
    if let Some(tx) = tx {
        params["tx_id"] = json!(tx);
    }
    let r = ok(s, st, adapter, "run_tests", params);
    assert!(
        !Path::new(r["workspace"].as_str().unwrap()).exists(),
        "scratch workspace leaked: {r:#}"
    );
    r
}

#[test]
fn text_containers_run_tests_warm_cargo_target_dir_keeps_repo_root_immutable() {
    let repo = write_fixture("runtests");
    let digest0 = tree_digest(&repo);
    let adapter = router();
    let base = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let mut store = open_store("runtests");
    store.ensure_root(base.clone(), "main").unwrap();
    let mut server = SgpServer::new(2, 16).with_repo_root(&repo);
    let s = &mut server;
    let st = &mut store;
    let expected_target = sace_sgp::test_runner::isolated_cargo_target_dir(Some(repo.as_path()));

    // Cold run on the committed base: passes (3 steps == step_count() 3).
    let cold = cargo_test(s, st, &adapter, None);
    assert_eq!(cold["passed"], true, "base must pass: {cold:#}");
    let target = PathBuf::from(printed(&cold, "SACE_E2E_TARGET_DIR="));
    assert_eq!(
        target, expected_target,
        "run_tests must pin the isolated target dir"
    );
    assert!(
        !target.starts_with(&repo),
        "CARGO_TARGET_DIR must live outside repo_root: {}",
        target.display()
    );
    assert!(target.is_dir(), "target dir must persist after the run");
    let exe =
        sace_host::canonical_plain(&PathBuf::from(printed(&cold, "SACE_E2E_TEST_EXE="))).unwrap();
    let real_target = sace_host::canonical_plain(&target).unwrap();
    assert!(
        exe.starts_with(&real_target),
        "test binary built outside the target dir: {}",
        exe.display()
    );
    let sentinel = target.join("sace-text-e2e-warm.sentinel");
    fs::write(&sentinel, "warm").unwrap();

    // Staged tx with ONLY the Rust half: the real test catches the Rust/DSL mismatch.
    let tx = ok(s, st, &adapter, "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    let step_id = sym(&base, "src/lib.rs", "step_count").symbol_id.clone();
    let flow_id = sym(&base, "flow.txt", DOCUMENT_NAME).symbol_id.clone();
    ok(
        s,
        st,
        &adapter,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": step_id, "body": STEP_COUNT_AFTER }),
    );
    let half = cargo_test(s, st, &adapter, Some(tx));
    assert_eq!(half["passed"], false, "Rust-only edit must fail: {half:#}");
    let out = format!("{}{}", half["stdout"], half["stderr"]);
    assert!(
        out.contains("flow.txt and step_count() disagree"),
        "{half:#}"
    );

    // Both halves staged: passes, reusing the SAME warm target dir (sentinel survives).
    ok(
        s,
        st,
        &adapter,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": flow_id, "body": flow_after() }),
    );
    let warm = cargo_test(s, st, &adapter, Some(tx));
    assert_eq!(
        warm["passed"], true,
        "atomic Rust + DSL edit must pass: {warm:#}"
    );
    assert_eq!(warm["tx_id"], json!(tx));
    assert_eq!(
        PathBuf::from(printed(&warm, "SACE_E2E_TARGET_DIR=")),
        target
    );
    assert!(
        sace_host::canonical_plain(&PathBuf::from(printed(&warm, "SACE_E2E_TEST_EXE=")))
            .unwrap()
            .starts_with(&real_target)
    );
    assert_eq!(
        fs::read_to_string(&sentinel).unwrap(),
        "warm",
        "warm CARGO_TARGET_DIR must be reused, not wiped"
    );
    let _ = fs::remove_file(&sentinel);

    // repo_root is bit-for-bit immutable: no target/, no Cargo.lock, no projected edits.
    assert_eq!(tree_digest(&repo), digest0, "run_tests mutated repo_root");
    assert!(!repo.join("target").exists());
    assert!(!repo.join("Cargo.lock").exists());
    assert_eq!(
        fs::read(repo.join("flow.txt")).unwrap(),
        FLOW_TXT.as_bytes()
    );
    assert_eq!(
        fs::read(repo.join("src/lib.rs")).unwrap(),
        LIB_RS.as_bytes()
    );
    assert_binaries_intact(&repo, "[run_tests]");
    ok(s, st, &adapter, "abort", json!({ "tx_id": tx }));
}
