//! # `sace-adapter-sql` — built-in pure-Rust SQL (`.sql`) adapter
//!
//! Every `.sql` file (`PostgreSQL`, `SQLite` or `MySQL`) is partitioned LOSSLESSLY into one
//! symbol per statement, whose concatenation in `(order_rank, symbol_id)` order is exactly the
//! original bytes (statement order is preserved, which matters for migrations). A symbol holds
//! its leading comments / blank lines, the statement and the rest of its terminator line;
//! trailing comments after the last statement form one `trivia` symbol.
//!
//! - Kinds: `table`, `view`, `materialized_view`, `index`, `function`, `procedure`, `trigger`,
//!   `type`, `enum`, `domain`, `policy`, `sequence`, and `statement` for everything else
//!   (`ALTER TABLE`, `INSERT`, `GRANT`, ...: named `<verb> <target>`, `#n` for repeats).
//!   DDL symbols are named after their object; the schema qualifier is the `namespace`.
//! - Contracts: tables list their columns with normalized types and `NOT NULL` / `PRIMARY KEY`
//!   / `UNIQUE` / `REFERENCES`; views their output columns; functions / procedures their
//!   parameter and return types; other statements their normalized text.
//! - Edges: `REFERENCES t`, `ON t` (index / trigger / policy), `FROM` / `JOIN` / `INSERT INTO` /
//!   `UPDATE` targets and `EXECUTE FUNCTION f` / `CALL p`, resolved to the defining symbols.
//! - Validation: unterminated strings / quoted identifiers / dollar quotes / comments,
//!   unbalanced parentheses and malformed DDL headers (exact symbol + line); duplicate
//!   `CREATE TABLE` / `VIEW` / `INDEX` names outside migration directories; `REFERENCES` /
//!   `ON` targets that no table defines, and `REFERENCES t (c)` / `CREATE INDEX ... ON t (c)`
//!   columns that a known table `t` does not define (its `CREATE TABLE` columns plus `ALTER
//!   TABLE ... ADD COLUMN` additions). Pre-existing ones are an import-time baseline.

use model::{
    ColumnIndex, MemberCtx, NameIndex, baseline_keys, contract_of, ctx_in, describe, member_ctxs,
    members, resolve_refs, slug,
};
pub use model::{TRIVIA_KIND, UNKNOWN_TABLE_PREFIX, is_migration_path, is_sql_path};
use sace_engine::{
    CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis, SyntaxError,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Adapter language identifier for `sace-adapter-sql`.
pub const LANGUAGE: &str = "sql";

pub mod check;
pub mod lexer;
pub mod model;
pub mod split;
pub mod stmt;

/// Directories never scanned for `.sql` files.
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "vendor",
    "dist",
    "build",
    ".next",
    ".lake",
    ".venv",
    "__pycache__",
];

/// The SQL [`LanguageAdapter`] (see the crate docs).
#[derive(Debug, Clone, Copy, Default)]
pub struct SqlAdapter;

/// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for `.sql` files under
/// `root`: Git's view of the work tree inside one, else a plain walk; [`SKIP_DIRS`], symlinks and
/// nested repositories skipped.
fn discovery(root: &Path) -> sace_host::WorkspaceDiscovery<'static> {
    sace_host::WorkspaceDiscovery::new(root)
        .select(is_sql_path)
        .skip_dirs(SKIP_DIRS)
        .filter_ignored(false)
        .root_gitignore(false)
}

/// Sorted repo-relative paths of every `.sql` file [`discovery`] lists under `root`.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
}

impl SqlAdapter {
    pub fn new() -> Self {
        Self
    }

    /// Partition `text` (file `rel`) into its container and statement symbols (refs, contracts
    /// and docs are filled by [`Self::relink`]).
    pub fn build_file(rel: &str, text: &str, path_slug: &str) -> (Container, Vec<SymbolVersion>) {
        let cid = format!("ctr_sql_{path_slug}");
        let dialect = lexer::detect_dialect(text);
        let part = split::partition(text, dialect, ";");
        let mut names: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let mut syms = Vec::new();
        for (i, chunk) in part.chunks.iter().enumerate() {
            let body = &text[chunk.start..chunk.end];
            let ctx = MemberCtx {
                dialect,
                delimiter: chunk.delimiter.clone(),
                last: i + 1 == part.chunks.len(),
            };
            let d = describe(body, &ctx);
            let kind = d.stmt.kind.to_string();
            let namespace = d.stmt.namespace.clone();
            let n = names
                .entry((namespace.clone(), d.stmt.display.clone()))
                .or_insert(0);
            *n += 1;
            let display = if *n == 1 {
                d.stmt.display.clone()
            } else {
                format!("{}#{n}", d.stmt.display)
            };
            let tail = match kind.as_str() {
                "statement" => format!("stmt_{}", slug(&d.stmt.display)),
                k if k == TRIVIA_KIND => TRIVIA_KIND.to_string(),
                k => {
                    let full = if namespace.is_empty() {
                        d.stmt.display.clone()
                    } else {
                        format!("{namespace}.{}", d.stmt.display)
                    };
                    format!("{k}_{}", slug(&full))
                }
            };
            let base = format!("sym_sql_{path_slug}__{tail}");
            let mut sid = base.clone();
            let mut k = 2;
            while !taken.insert(sid.clone()) {
                sid = format!("{base}_{k}");
                k += 1;
            }
            let order_rank = u64::try_from(i + 1)
                .unwrap_or(u64::MAX)
                .saturating_mul(1024);
            let mut sv = SymbolVersion {
                symbol_id: sid,
                alive: true,
                language: LANGUAGE.into(),
                kind,
                display_name: display,
                namespace,
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                body: body.to_string(),
                doc: d.doc.clone(),
                contract: contract_of(&d),
                refs: BTreeSet::new(),
                order_rank,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                source_line: None,
                last_commit: String::new(),
                sym_ver: 0,
            };
            sv.rehash();
            syms.push(sv);
        }
        let kind = if is_migration_path(rel) {
            "migration"
        } else {
            "schema"
        };
        let mut ctr = Container::new(cid, LANGUAGE, kind, rel, true);
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        (ctr, syms)
    }

    /// Re-extract refs, contract and doc of every live SQL symbol in `containers` (all SQL
    /// containers when `None`) with IMPORT semantics: every unknown `REFERENCES` / `ON` target
    /// joins the statement's baseline. Recomputes `snapshot_id`.
    pub fn relink(snapshot: &mut Snapshot, containers: Option<&BTreeSet<ContainerId>>) {
        let updates: Vec<(SymbolId, BTreeSet<DependencyEdge>, Contract, String)> = {
            let index = NameIndex::build(snapshot);
            let columns = ColumnIndex::build(snapshot);
            let target_containers: Vec<&ContainerId> = snapshot
                .containers
                .iter()
                .filter(|(cid, ctr)| {
                    ctr.language == LANGUAGE && containers.is_none_or(|c| c.contains(*cid))
                })
                .map(|(cid, _)| cid)
                .collect();
            let analyze = |cid: &&ContainerId| {
                let mems = members(snapshot, cid);
                mems.iter()
                    .zip(member_ctxs(&mems))
                    .map(|(sv, ctx)| {
                        let d = describe(&sv.body, &ctx);
                        (
                            sv.symbol_id.clone(),
                            resolve_refs(&index, &columns, &sv.symbol_id, &d.stmt, None),
                            contract_of(&d),
                            d.doc,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            sace_host::parallel_map(&target_containers, analyze)
                .unwrap_or_else(|_| target_containers.iter().map(analyze).collect())
                .into_iter()
                .flatten()
                .collect()
        };
        for (sid, refs, contract, doc) in updates {
            if let Some(sv) = snapshot.symbols.get_mut(&sid)
                && (sv.refs != refs || sv.contract != contract || sv.doc != doc)
            {
                sv.refs = refs;
                sv.contract = contract;
                sv.doc = doc;
                sv.rehash();
            }
        }
        snapshot.compute_id();
    }

    /// Import the files [`discovery`] loaded (a non-UTF-8 file cannot round-trip through a
    /// `String` body, so it stays out).
    fn import_loaded(loaded: &sace_host::Loaded) -> Result<Snapshot, String> {
        loaded.report("sace-adapter-sql");
        let mut snap = Snapshot::default();
        let extracted = sace_host::parallel_map(&loaded.files, |(rel, text)| {
            let path_slug = sace_model::sha256_hex(rel.as_bytes());
            Self::build_file(rel, text, &path_slug)
        })?;
        for (ctr, syms) in extracted {
            for sv in syms {
                snap.symbols.insert(sv.symbol_id.clone(), sv);
            }
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        Self::relink(&mut snap, None);
        Ok(snap)
    }

    /// Refs (baseline-ratcheted), contract and doc of `symbol` against `overlay`.
    fn analyze(overlay: &Snapshot, symbol: &SymbolVersion) -> SymbolAnalysis {
        let ctx = ctx_in(overlay, symbol);
        let d = describe(&symbol.body, &ctx);
        let index = NameIndex::build(overlay);
        let columns = if d.stmt.col_refs.is_empty() {
            ColumnIndex::default()
        } else {
            ColumnIndex::build(overlay)
        };
        let baseline = baseline_keys(&symbol.refs);
        SymbolAnalysis {
            refs: resolve_refs(
                &index,
                &columns,
                &symbol.symbol_id,
                &d.stmt,
                Some(&baseline),
            ),
            contract: contract_of(&d),
            doc: Some(d.doc),
        }
    }
}

impl LanguageAdapter for SqlAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }

    /// SQL symbols whose stored edges point at a symbol this tx deletes are re-analysed (a
    /// `FROM` read simply drops; a `REFERENCES` / `ON` target is reported by validation).
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let dead: BTreeSet<&SymbolId> = writes
            .iter()
            .filter(|(_, sv)| !sv.alive)
            .map(|(id, _)| id)
            .collect();
        if dead.is_empty() {
            return BTreeMap::new();
        }
        let affected: Vec<&SymbolVersion> = snapshot
            .live_symbols()
            .map(|(_, sv)| sv)
            .filter(|sv| sv.language == LANGUAGE && !writes.contains_key(&sv.symbol_id))
            .filter(|sv| {
                sv.refs
                    .iter()
                    .any(|e| e.kind != EdgeKind::Unresolved && dead.contains(&e.to))
            })
            .collect();
        if affected.is_empty() {
            return BTreeMap::new();
        }
        let mut overlay = snapshot.clone();
        for (sid, sv) in writes {
            overlay.symbols.insert(sid.clone(), sv.clone());
        }
        let mut out = BTreeMap::new();
        for sv in affected {
            let a = Self::analyze(&overlay, sv);
            if a.refs != sv.refs {
                let mut next = sv.clone();
                next.refs = a.refs;
                next.rehash();
                out.insert(next.symbol_id.clone(), next);
            }
        }
        out
    }

    /// `Identical` for equal contracts, `Compatible` when every line of the old contract
    /// survives (a column added to a table), `Breaking` otherwise.
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            return CompatClass::Identical;
        }
        let new_lines: BTreeSet<&str> = new.surface.lines().collect();
        let mut old_lines = old.surface.lines();
        let head_same = old_lines.next() == new.surface.lines().next();
        if head_same && old_lines.all(|l| new_lines.contains(l)) {
            CompatClass::Compatible
        } else {
            CompatClass::Breaking
        }
    }

    /// SQL symbols with a resolved edge to `target`.
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(sid, sv)| {
                *sid != target
                    && sv.language == LANGUAGE
                    && sv
                        .refs
                        .iter()
                        .any(|e| &e.to == target && e.kind != EdgeKind::Unresolved)
            })
            .map(|(sid, _)| sid.clone())
            .collect()
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let diags = check::validate(overlay_snapshot, to_check);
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
        for sv in members(snapshot, container_id) {
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let a = Self::analyze(overlay_snapshot, symbol);
        Ok((a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        Ok(Self::analyze(overlay_snapshot, symbol))
    }

    /// One statement (any common delimiter: `;`, `$$`, `//`, `;;`, `|`), or one trivia block.
    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let dialect = lexer::detect_dialect(body);
        let fail = |line: u32, message: String| ParsedSymbol {
            ok: false,
            syntax_error: Some(SyntaxError { line, message }),
            ..ParsedSymbol::default()
        };
        if body.trim().is_empty() {
            return Ok(fail(1, "empty SQL body".into()));
        }
        let mut first_error: Option<(u32, String)> = None;
        for delimiter in [";", "$$", "//", ";;", "|"] {
            let ctx = MemberCtx {
                dialect,
                delimiter: delimiter.into(),
                last: true,
            };
            let d = describe(body, &ctx);
            let probe = SymbolVersion {
                symbol_id: String::new(),
                alive: true,
                language: LANGUAGE.into(),
                kind: d.stmt.kind.into(),
                display_name: d.stmt.display.clone(),
                namespace: d.stmt.namespace.clone(),
                source_line: None,
                container_id: String::new(),
                parent_id: None,
                visibility: "public".into(),
                body: body.to_string(),
                doc: String::new(),
                contract: Contract::new(LANGUAGE, ""),
                refs: BTreeSet::new(),
                order_rank: 0,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
            };
            let diags = check::syntax_diags(&probe, &ctx);
            if let Some(d) = diags.first() {
                first_error.get_or_insert((d.line, d.message.clone()));
                continue;
            }
            return Ok(ParsedSymbol {
                ok: true,
                kind: Some(d.stmt.kind.to_string()),
                namespace: Some(d.stmt.namespace.clone()),
                display_name: Some(d.stmt.display.clone()),
                visibility: Some("public".into()),
                contract: Some(contract_of(&d)),
                doc: Some(d.doc),
                syntax_error: None,
            });
        }
        let (line, message) = first_error.unwrap_or((1, "unparseable SQL".into()));
        Ok(fail(line, message))
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let loaded = discovery(Path::new(repo_root)).load_repo()?;
        Self::import_loaded(&loaded)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let loaded = discovery(Path::new(repo_root)).load_files(rel_paths)?;
        Self::import_loaded(&loaded)
    }

    /// [`Self::import_files`] of a root holding only `content` at `path`, without touching disk:
    /// the import reads nothing beyond the loaded file.
    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        let loaded = discovery(Path::new("")).load_in_memory(path, content);
        Ok(Self::import_loaded(&loaded)?)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_engine::visibility_is_one_of(&symbol.visibility, &["public"])
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        is_sql_path(path).then(|| LANGUAGE.to_string())
    }

    /// Names a validation slice must contain: every `REFERENCES` / `ON` target not yet bound by
    /// a stored edge, plus every table a column list names (an `ALTER TABLE ... ADD COLUMN` in
    /// another file may define the column, and no edge leads to it). Other defined names are NOT
    /// seeded: a seed is also a Phase 2 staleness guard, so seeding `audit_log` would make an
    /// edit of that table re-check against any concurrent edit of a statement that merely
    /// mentions it.
    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        if symbol.language != LANGUAGE {
            return Vec::new();
        }
        let ctx = MemberCtx {
            dialect: lexer::detect_dialect(&symbol.body),
            delimiter: ";".into(),
            last: true,
        };
        let d = describe(&symbol.body, &ctx);
        let mut out = BTreeSet::new();
        for r in d.stmt.refs.iter().filter(|r| model::validated(r.role)) {
            let s = slug(r.name.last());
            let bound = symbol
                .refs
                .iter()
                .any(|e| e.kind != EdgeKind::Unresolved && e.to.contains(&s));
            if !bound {
                out.insert(r.name.last().to_string());
            }
        }
        for cr in &d.stmt.col_refs {
            out.insert(cr.table.last().to_string());
        }
        out.into_iter().filter(|p| !p.is_empty()).collect()
    }

    fn link_partial_import(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<(), String> {
        let mut view = context.clone();
        let reimported: BTreeSet<ContainerId> = partial.containers.keys().cloned().collect();
        view.symbols
            .retain(|_, sv| !reimported.contains(&sv.container_id));
        for (cid, c) in &partial.containers {
            view.containers.insert(cid.clone(), c.clone());
        }
        for (sid, sv) in &partial.symbols {
            view.symbols.insert(sid.clone(), sv.clone());
        }
        let sql: BTreeSet<ContainerId> = partial
            .containers
            .iter()
            .filter(|(_, c)| c.language == LANGUAGE)
            .map(|(id, _)| id.clone())
            .collect();
        Self::relink(&mut view, Some(&sql));
        for (sid, sv) in &mut partial.symbols {
            if let Some(linked) = view.symbols.get(sid) {
                sv.clone_from(linked);
            }
        }
        partial.compute_id();
        Ok(())
    }
}

#[cfg(test)]
mod tests;
