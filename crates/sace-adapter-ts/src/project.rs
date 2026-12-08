//! TypeScript / JavaScript import and projection.
//!
//! Class methods and the bindings of a multi-binding `const a = 1, b = 2;` are child symbols of
//! their class / binding group. A parent's stored body is its OWN source with every child cut
//! out (no marker text); each child's slot is its `order_rank`, the shared structural scheme of
//! [`sace_host::cut_children`] / [`sace_host::place_children`]: for a class, relative to the
//! class body braces and its own (non-method) elements, re-derived by parsing the stored body;
//! for a binding group, relative to the group text. A child without a slot rank (created later)
//! is appended before the class's closing `}` / after the group's last binding.
//!
//! Migration: bodies stored by adapter versions that embedded per-method marker comments in the
//! parent are not rewritten in place; re-import those containers (`sync_from_git`) so the stored
//! parents and child ranks follow this scheme.

use crate::LANGUAGE;
use crate::extract::{DeclarationSpan, inspect, line_at, stored_class_layout};
use oxc_span::SourceType;
use sace_host::{MemberLayout, cut_children, is_slot_rank, place_children, slot_separator};
use sace_model::{
    Container, ContainerId, Contract, ProjectedContainer, Snapshot, SymbolId, SymbolMapEntry,
    SymbolVersion, sha256_hex,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

pub(crate) const SKIP_DIRS: &[&str] = &[
    ".git",
    ".next",
    ".nx",
    ".svelte-kit",
    ".terraform",
    "_build",
    "_site",
    "build",
    "cdk.out",
    "coverage",
    "dist",
    "node_modules",
    "out",
    "target",
    "vendor",
];

#[derive(Debug)]
struct ImportedFile<'a> {
    path: &'a str,
    text: &'a str,
    container_id: ContainerId,
    symbols: Vec<SymbolVersion>,
    maps: Vec<SymbolMapEntry>,
    import_uses: Vec<(SymbolId, Vec<crate::extract::ImportSpecifierUse>)>,
    has_children: bool,
    declaration_offset: usize,
    declaration_line: u32,
    names: BTreeMap<(&'static str, String), u32>,
}

impl ImportedFile<'_> {
    fn symbol(&self, kind: &str, namespace: &str, name: String, id: SymbolId) -> SymbolVersion {
        SymbolVersion {
            symbol_id: id,
            alive: true,
            language: LANGUAGE.into(),
            kind: kind.into(),
            display_name: name,
            namespace: namespace.into(),
            container_id: self.container_id.clone(),
            parent_id: None,
            visibility: "private".into(),
            body: String::new(),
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
            source_line: None,
        }
    }

    fn trivia(&mut self, start: u32, end: u32) {
        let Some(body) = self.text.get(start as usize..end as usize) else {
            return;
        };
        if body.is_empty() {
            return;
        }
        let index = self.symbols.len();
        let name = format!("__trivia_{index}");
        let id = stable_id("sym", &format!("{}:layout:{name}", self.path));
        let mut symbol = self.symbol("trivia", "layout", name, id);
        symbol.body = body.to_string();
        self.push(symbol);
    }

    fn declaration(&mut self, mut declaration: DeclarationSpan) {
        let mut symbol = self.declaration_symbol(&declaration);
        if !declaration.import_uses.is_empty() {
            self.import_uses.push((
                symbol.symbol_id.clone(),
                std::mem::take(&mut declaration.import_uses),
            ));
        }
        let base = declaration.start as usize;
        let text = self
            .text
            .get(base..declaration.span.end as usize)
            .unwrap_or_default();
        let spans = std::mem::take(&mut declaration.children);
        let cut = declaration
            .layout
            .as_ref()
            .filter(|_| !spans.is_empty())
            .and_then(|layout| {
                let local = |range: &Range<usize>| {
                    Some(range.start.checked_sub(base)?..range.end.checked_sub(base)?)
                };
                let layout = MemberLayout {
                    region: local(&layout.region)?,
                    own: layout.own.iter().map(local).collect::<Option<_>>()?,
                };
                let ranges = spans
                    .iter()
                    .map(|child| local(&(child.start as usize..child.span.end as usize)))
                    .collect::<Option<Vec<_>>>()?;
                let cut = cut_children(text, &layout, &ranges)?;
                Some((cut, ranges))
            });
        let Some((cut, ranges)) = cut else {
            // No structural slot for some child: the declaration stays ONE symbol.
            if symbol.kind != "binding_group" && !text.is_empty() {
                self.maps.push(SymbolMapEntry {
                    start_byte: base,
                    end_byte: base + text.len(),
                    symbol_id: Some(symbol.symbol_id.clone()),
                    line_offset: 1,
                });
            }
            symbol.body = text.to_string();
            self.push(symbol);
            return;
        };
        self.has_children = true;
        symbol.body = cut.reduced;
        let mut children = Vec::with_capacity(spans.len());
        let is_binding_group = symbol.kind == "binding_group";
        let mut cursor = base;
        for ((child, range), rank) in spans.iter().zip(ranges).zip(cut.ranks) {
            let mut child_symbol = self.declaration_symbol(child);
            child_symbol.parent_id = Some(symbol.symbol_id.clone());
            child_symbol.body = text.get(range.clone()).unwrap_or_default().to_string();
            let child_start = base + range.start;
            let child_end = base + range.end;
            if !is_binding_group {
                let sep_len = slot_separator(rank).len();
                let parent_end = child_start.saturating_sub(sep_len).max(cursor);
                if cursor < parent_end {
                    self.maps.push(SymbolMapEntry {
                        start_byte: cursor,
                        end_byte: parent_end,
                        symbol_id: Some(symbol.symbol_id.clone()),
                        line_offset: 1,
                    });
                }
                cursor = child_end;
            }
            if child_start < child_end {
                self.maps.push(SymbolMapEntry {
                    start_byte: child_start,
                    end_byte: child_end,
                    symbol_id: Some(child_symbol.symbol_id.clone()),
                    line_offset: 1,
                });
            }
            children.push((child_symbol, rank));
        }
        if !is_binding_group && cursor < base + text.len() {
            self.maps.push(SymbolMapEntry {
                start_byte: cursor,
                end_byte: base + text.len(),
                symbol_id: Some(symbol.symbol_id.clone()),
                line_offset: 1,
            });
        }
        self.push(symbol);
        for (child, rank) in children {
            self.push_ranked(child, Some(rank));
        }
    }

    fn declaration_symbol(&mut self, declaration: &DeclarationSpan) -> SymbolVersion {
        let occurrence = self
            .names
            .entry((declaration.namespace, declaration.name.clone()))
            .or_default();
        let name = if *occurrence == 0 {
            declaration.name.clone()
        } else {
            format!("{}#{occurrence}", declaration.name)
        };
        *occurrence += 1;
        let key = format!("{}:{}:{name}", self.path, declaration.namespace);
        let mut symbol = self.symbol(
            declaration.kind,
            declaration.namespace,
            name,
            stable_id("sym", &key),
        );
        symbol.doc.clone_from(&declaration.doc);
        symbol.visibility = declaration.visibility.into();
        symbol.contract = Contract::new(LANGUAGE, &declaration.surface);
        let offset = declaration.span.start as usize;
        let preceding = self
            .text
            .get(self.declaration_offset..offset)
            .unwrap_or_default();
        self.declaration_line = self
            .declaration_line
            .saturating_add(line_at(preceding, preceding.len()).saturating_sub(1));
        self.declaration_offset = offset;
        symbol.source_line = Some(self.declaration_line);
        symbol
    }

    fn push(&mut self, symbol: SymbolVersion) {
        self.push_ranked(symbol, None);
    }

    /// Push `symbol` with its slot `rank` (a child), else the next sequential rank.
    fn push_ranked(&mut self, mut symbol: SymbolVersion, rank: Option<u64>) {
        symbol.order_rank = rank.unwrap_or_else(|| {
            u64::try_from(self.symbols.len())
                .unwrap_or(u64::MAX)
                .saturating_add(1)
                .saturating_mul(1024)
        });
        symbol.rehash();
        self.symbols.push(symbol);
    }
}

fn stable_id(prefix: &str, key: &str) -> String {
    let hash = sha256_hex(key.as_bytes());
    format!("{prefix}_{}", hash.get(..12).unwrap_or(&hash))
}

pub(crate) fn build_file(
    path: &str,
    text: &str,
    source_type: SourceType,
) -> (Container, Vec<SymbolVersion>) {
    let built = build_file_with_map(path, text, source_type);
    (built.container, built.symbols)
}

#[derive(Debug, Default)]
struct Projection {
    text: String,
    map: Vec<SymbolMapEntry>,
}

impl Projection {
    fn push(&mut self, text: &str, symbol: Option<&SymbolVersion>, line: u32) {
        if text.is_empty() {
            return;
        }
        let start_byte = self.text.len();
        self.text.push_str(text);
        self.map.push(SymbolMapEntry {
            start_byte,
            end_byte: self.text.len(),
            symbol_id: symbol.map(|symbol| symbol.symbol_id.clone()),
            line_offset: line,
        });
    }

    fn line_boundary(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with(['\n', '\r', '\u{2028}', '\u{2029}']) {
            self.push("\n", None, 0);
        }
    }

    fn imports(&mut self, imports: &[String]) {
        for import in imports {
            self.line_boundary();
            self.push(import, None, 0);
            self.line_boundary();
        }
    }

    /// `body[from..to]`, a fragment of `parent`'s own text.
    fn parent_text(&mut self, body: &str, range: Range<usize>, parent: &SymbolVersion) {
        let line = line_at(body, range.start);
        self.push(body.get(range).unwrap_or_default(), Some(parent), line);
    }

    /// The children with a slot rank at their placed offsets in `body`, then the others.
    fn placed<'s>(
        body: &str,
        layout: &MemberLayout,
        children: &[&'s SymbolVersion],
    ) -> (Vec<(usize, &'s SymbolVersion)>, Vec<&'s SymbolVersion>) {
        let (slotted, additions): (Vec<&SymbolVersion>, Vec<&SymbolVersion>) = children
            .iter()
            .copied()
            .partition(|child| is_slot_rank(child.order_rank));
        let ranks: Vec<u64> = slotted.iter().map(|child| child.order_rank).collect();
        let placed = place_children(body, layout, &ranks)
            .into_iter()
            .zip(slotted)
            .filter_map(|(offset, child)| Some((offset?, child)))
            .collect();
        (placed, additions)
    }

    fn class(
        &mut self,
        symbol: &SymbolVersion,
        children: &[&SymbolVersion],
        source_type: SourceType,
    ) {
        let body = symbol.body.as_str();
        let layout = stored_class_layout(body, source_type);
        let close = layout
            .as_ref()
            .map(|layout| layout.region.end)
            .or_else(|| body.rfind('}'));
        let layout = layout.unwrap_or(MemberLayout {
            region: 0..body.len(),
            own: Vec::new(),
        });
        let (placed, additions) = Self::placed(body, &layout, children);
        let mut cursor = 0;
        for (offset, child) in placed {
            self.parent_text(body, cursor..offset, symbol);
            self.push(&slot_separator(child.order_rank), None, 0);
            self.push(&child.body, Some(child), 1);
            cursor = offset;
        }
        if !additions.is_empty() {
            // New methods go before the class's closing `}`, each on its own line.
            if let Some(close) = close.filter(|close| *close >= cursor) {
                self.parent_text(body, cursor..close, symbol);
                cursor = close;
            }
            for child in additions {
                self.line_boundary();
                self.push(&child.body, Some(child), 1);
            }
            self.line_boundary();
        }
        self.parent_text(body, cursor..body.len(), symbol);
    }

    fn binding_group(&mut self, body: &str, children: &[&SymbolVersion]) {
        if children.is_empty() {
            return;
        }
        let layout = MemberLayout {
            region: 0..body.len(),
            own: Vec::new(),
        };
        let (mut placed, additions) = Self::placed(body, &layout, children);
        // New bindings follow the last placed one, else go before the statement's `;`.
        let at = placed
            .last()
            .map(|(offset, _)| *offset)
            .or_else(|| body.rfind(';'))
            .unwrap_or(body.len());
        placed.extend(additions.into_iter().map(|child| (at, child)));
        // The group's own text holds one separator comma per original binding boundary:
        // exactly one is kept between two live bindings, none before the first or after the last.
        let mut cursor = 0;
        for (index, (offset, child)) in placed.into_iter().enumerate() {
            self.separator(body.get(cursor..offset).unwrap_or_default(), index > 0);
            self.push(&slot_separator(child.order_rank), None, 0);
            self.push(&child.body, Some(child), 1);
            cursor = offset;
        }
        self.separator(body.get(cursor..).unwrap_or_default(), false);
    }

    /// Push a binding group's layout `gap`, keeping only its first separator comma when
    /// `between` two bindings (adding one when it has none) and dropping every comma otherwise.
    fn separator(&mut self, gap: &str, between: bool) {
        let commas = Self::separator_commas(gap);
        if between && commas.is_empty() {
            self.push(", ", None, 0);
        }
        let mut cursor = 0;
        for (index, comma) in commas.into_iter().enumerate() {
            if between && index == 0 {
                continue;
            }
            self.push(gap.get(cursor..comma).unwrap_or_default(), None, 0);
            cursor = comma + 1;
        }
        self.push(gap.get(cursor..).unwrap_or_default(), None, 0);
    }

    /// Byte offsets of the commas of a layout `gap`, outside comments.
    fn separator_commas(gap: &str) -> Vec<usize> {
        let mut commas = Vec::new();
        let mut rest = gap;
        while let Some(index) = rest.find([',', '/']) {
            let tail = rest.get(index..).unwrap_or_default();
            if tail.starts_with(',') {
                commas.push(gap.len() - tail.len());
                rest = tail.get(1..).unwrap_or_default();
            } else if let Some(comment) = tail.strip_prefix("/*") {
                rest = comment.split_once("*/").map_or("", |(_, after)| after);
            } else if let Some(comment) = tail.strip_prefix("//") {
                rest = comment
                    .find(['\n', '\r', '\u{2028}', '\u{2029}'])
                    .and_then(|end| comment.get(end..))
                    .unwrap_or_default();
            } else {
                rest = tail.get(1..).unwrap_or_default();
            }
        }
        commas
    }
}

pub(crate) fn project(
    snapshot: &Snapshot,
    container_id: &ContainerId,
) -> Result<ProjectedContainer, String> {
    let container = snapshot
        .containers
        .get(container_id)
        .ok_or_else(|| format!("container {container_id} not found"))?;
    let mut members = snapshot.live_symbols_in_container(container_id);
    members.sort_by_key(|member| (member.order_rank, member.symbol_id.as_str()));
    let mut children: BTreeMap<&str, Vec<&SymbolVersion>> = BTreeMap::new();
    for member in &members {
        if let Some(parent) = member.parent_id.as_deref() {
            children.entry(parent).or_default().push(member);
        }
    }

    let source_type = SourceType::from_path(Path::new(&container.path_meta))
        .unwrap_or_else(|_| SourceType::tsx());
    let mut result = Projection::default();
    let mut imports_pending = !container.external_imports.is_empty();
    let mut previous_authored = false;
    for symbol in members
        .into_iter()
        .filter(|symbol| symbol.parent_id.is_none())
    {
        if symbol.kind == "trivia" {
            result.push(&symbol.body, None, 0);
            continue;
        }
        if imports_pending {
            result.imports(&container.external_imports);
            imports_pending = false;
        }
        let authored = symbol.source_line.is_none();
        if authored || previous_authored {
            result.line_boundary();
        }
        if matches!(symbol.kind.as_str(), "class" | "binding_group") {
            let children = children
                .get(symbol.symbol_id.as_str())
                .map_or(&[][..], Vec::as_slice);
            if symbol.kind == "binding_group" {
                result.binding_group(&symbol.body, children);
            } else if !children.is_empty() {
                result.class(symbol, children, source_type);
            } else {
                result.push(&symbol.body, Some(symbol), 1);
            }
        } else {
            result.push(&symbol.body, Some(symbol), 1);
        }
        previous_authored = authored;
    }
    if imports_pending {
        result.imports(&container.external_imports);
    }

    Ok(ProjectedContainer {
        files: BTreeMap::from([(container.path_meta.clone(), result.text)]),
        maps: BTreeMap::from([(container.path_meta.clone(), result.map)]),
    })
}

pub(crate) fn source_type(relative: &str) -> Option<SourceType> {
    if relative.is_empty() || relative.contains(['\\', '\0']) {
        return None;
    }
    let path = Path::new(relative);
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(name) if !SKIP_DIRS.iter().any(|skip| name == *skip)))
    {
        return None;
    }
    SourceType::from_path(path).ok()
}

#[expect(clippy::disallowed_methods, reason = "opt-in import benchmark timings")]
pub(crate) fn import(
    root: &Path,
    paths: Option<&[String]>,
    configured_project: Option<&Path>,
) -> Result<Snapshot, String> {
    const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
    let timings = std::env::var("SACE_IMPORT_TIMINGS").as_deref() == Ok("1");
    let discover_start = timings.then(Instant::now);
    let root = sace_host::canonical_plain(root)
        .map_err(|error| format!("cannot open {}: {error}", root.display()))?;
    // The shared workspace walk: Git's view of the work tree, symlinks and nested repositories
    // (submodule / vendored checkouts) refused, non-UTF-8 files and case aliases reported.
    let discovery = sace_host::WorkspaceDiscovery::new(&root)
        .select(|relative| source_type(relative).is_some())
        .skip_dirs(SKIP_DIRS)
        .filter_ignored(false)
        .root_gitignore(false)
        .max_file_bytes(MAX_FILE_BYTES);
    let loaded = match paths {
        Some(paths) => discovery.load(paths)?,
        None => discovery.load_repo()?,
    };
    loaded.report("sace-adapter-ts");
    let discover = discover_start.map_or(Duration::ZERO, |start| start.elapsed());
    let extract_start = timings.then(Instant::now);
    let extracted = sace_host::parallel_try_map(&loaded.files, |(relative, text)| {
        let Some(source_type) = source_type(relative) else {
            return Ok(None);
        };
        let built = build_file_with_map(relative, text, source_type);
        let prepared = crate::resolve::prepared::analyze_prepared(
            relative,
            text,
            built.maps,
            built.import_uses,
            built.fatal_error,
            built.has_statements,
            built.has_children,
        )?;
        Ok::<_, String>(Some((
            relative.clone(),
            built.container,
            built.symbols,
            prepared,
        )))
    })?;
    drop(loaded);
    let mut snapshot = Snapshot::default();
    let mut prepared = Vec::with_capacity(extracted.len());
    for (relative, container, symbols, module) in extracted.into_iter().flatten() {
        snapshot
            .containers
            .insert(container.container_id.clone(), container);
        snapshot.symbols.extend(
            symbols
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol)),
        );
        prepared.push((relative, module));
    }
    let extract = extract_start.map_or(Duration::ZERO, |start| start.elapsed());
    let (analyze, link) =
        crate::resolve::link_import(&mut snapshot, &root, configured_project, prepared, timings)?;
    if timings {
        eprintln!(
            "[sace-import:ts] discover={}ms extract={}ms analyze={}ms link={}ms",
            discover.as_millis(),
            extract.as_millis(),
            analyze.as_millis(),
            link.as_millis(),
        );
    }
    snapshot.compute_id();
    Ok(snapshot)
}

pub(crate) struct BuiltFile {
    pub(crate) container: Container,
    pub(crate) symbols: Vec<SymbolVersion>,
    pub(crate) maps: Vec<SymbolMapEntry>,
    pub(crate) import_uses: Vec<(SymbolId, Vec<crate::extract::ImportSpecifierUse>)>,
    pub(crate) fatal_error: bool,
    pub(crate) has_statements: bool,
    pub(crate) has_children: bool,
}

pub(crate) fn build_file_with_map(path: &str, text: &str, source_type: SourceType) -> BuiltFile {
    let container_id = stable_id("ctr", path);
    let mut file = ImportedFile {
        path,
        text,
        container_id: container_id.clone(),
        symbols: Vec::new(),
        maps: Vec::new(),
        import_uses: Vec::new(),
        has_children: false,
        declaration_offset: 0,
        declaration_line: 1,
        names: BTreeMap::new(),
    };
    let extracted = inspect(text, source_type, false);
    let mut cursor = 0;
    for declaration in extracted.declarations {
        file.trivia(cursor, declaration.start);
        cursor = declaration.span.end;
        file.declaration(declaration);
    }
    file.trivia(cursor, u32::try_from(text.len()).unwrap_or(u32::MAX));
    let mut container = Container::new(container_id, LANGUAGE, "module", path, true);
    container.members = file
        .symbols
        .iter()
        .map(|symbol| symbol.symbol_id.clone())
        .collect();
    container.rehash();
    BuiltFile {
        container,
        symbols: file.symbols,
        maps: file.maps,
        import_uses: file.import_uses,
        fatal_error: extracted.fatal_error,
        has_statements: extracted.has_statements,
        has_children: file.has_children,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use sace_model::{EdgeKind, Snapshot};

    #[test]
    fn imports_nested_site_sources_without_indexing_site_build_output()
    -> Result<(), Box<dyn std::error::Error>> {
        let scratch = sace_host::ScratchDir::new("sace-ts-site-sources")?;
        let root = scratch.path();
        let site_module = "libs/command/api/src/lib/site/runtime.ts";
        let caller_module = "libs/command/api/src/lib/compose.ts";
        let generated = "libs/command/api/_site/output.ts";
        let ignored = "site/output.ts";
        let files = [
            (site_module, "export function startSite() {}\n"),
            (
                caller_module,
                "import { startSite } from './site/runtime';\nexport function compose() { startSite(); }\n",
            ),
            (generated, "export function generated() {}\n"),
            (ignored, "export function ignored() {}\n"),
        ];
        for (path, source) in files {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().ok_or("fixture parent missing")?)?;
            std::fs::write(file, source)?;
        }
        std::fs::write(root.join(".gitignore"), "/site/\n")?;
        assert!(
            sace_host::program_command("git", None)
                .current_dir(root)
                .args(["init", "-q"])
                .status()?
                .success()
        );
        assert!(
            sace_host::program_command("git", None)
                .current_dir(root)
                .args(["add", "--", site_module, caller_module, generated])
                .status()?
                .success()
        );
        let explicit = [site_module, caller_module, generated].map(str::to_owned);
        for paths in [None, Some(explicit.as_slice())] {
            let snapshot = super::import(root, paths, None)?;
            let imported: Vec<_> = snapshot
                .containers
                .values()
                .map(|container| container.path_meta.as_str())
                .collect();
            assert_eq!(imported.len(), 2, "{imported:?}");
            assert!(imported.contains(&site_module), "{imported:?}");
            assert!(imported.contains(&caller_module), "{imported:?}");
            let target = snapshot
                .symbols
                .values()
                .find(|symbol| symbol.display_name == "startSite")
                .ok_or("site source symbol missing")?;
            let caller = snapshot
                .symbols
                .values()
                .find(|symbol| symbol.display_name == "compose")
                .ok_or("caller symbol missing")?;
            assert!(
                caller
                    .refs
                    .iter()
                    .any(|edge| { edge.kind == EdgeKind::Calls && edge.to == target.symbol_id })
            );
        }
        Ok(())
    }

    #[test]
    fn import_worker_snapshot() -> Result<(), Box<dyn std::error::Error>> {
        let Some(root) = std::env::var_os("SACE_TS_IMPORT_TEST_ROOT") else {
            return Ok(());
        };
        let root = Path::new(&root);
        let output = std::env::var_os("SACE_TS_IMPORT_TEST_OUTPUT").ok_or("missing output file")?;
        let snapshot = super::import(root, None, None)?;
        std::fs::write(output, serde_json::to_vec(&snapshot)?)?;
        Ok(())
    }

    #[test]
    fn parallel_import_matches_serial_import_and_lazy_linker()
    -> Result<(), Box<dyn std::error::Error>> {
        let scratch = sace_host::ScratchDir::new("sace-ts-parallel-import")?;
        let root = scratch.path();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@fixture/*":["./*"]},"jsx":"preserve"}}"#,
        )?;
        std::fs::write(
            root.join("base.ts"),
            concat!(
                "export interface Options { title: string }\r\n",
                "export class Base {\r\n",
                "  /** Multi-line\r\n   * comment. */\r\n",
                "  run() {}\r\n",
                "}\r\n",
            ),
        )?;
        std::fs::write(
            root.join("barrel.ts"),
            "export * from './base';
export { View } from './view';",
        )?;
        std::fs::write(
            root.join("view.tsx"),
            "import type { Options } from './base';
             export function View({ title }: Options) { return <div>{title}</div>; }",
        )?;
        std::fs::write(
            root.join("child.ts"),
            "import { Base } from './barrel';
             export class Child extends Base {
                 callInherited() { super.run(); }
                 callLocal() { this.callInherited(); }
                 callTyped(other: Base) { other.run(); }
             }",
        )?;
        // Exceed the host's parallel threshold and resolve the same aliases from many modules.
        for index in 0..16 {
            std::fs::write(
                root.join(format!("consumer{index}.tsx")),
                "import { View, type Options } from '@fixture/barrel';
                 export function Consumer(options: Options) { return <View {...options} />; }",
            )?;
        }

        let executable = std::env::current_exe()?;
        let run = |jobs: &str| -> Result<Snapshot, Box<dyn std::error::Error>> {
            let snapshot_path = root.join(format!("snapshot-{jobs}.json"));
            let output = sace_host::command(&executable)
                .args(["--exact", "project::tests::import_worker_snapshot"])
                .env("SACE_TS_IMPORT_TEST_ROOT", root)
                .env("SACE_TS_IMPORT_TEST_OUTPUT", &snapshot_path)
                .env("SACE_IMPORT_JOBS", jobs)
                .output()?;
            assert!(
                output.status.success(),
                "worker count {jobs}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            Ok(serde_json::from_slice(&std::fs::read(snapshot_path)?)?)
        };
        let serial = run("1")?;
        let parallel = run("4")?;
        assert_eq!(serial, parallel);

        let mut lazy = serial.clone();
        for symbol in lazy.symbols.values_mut() {
            symbol.refs.clear();
        }
        crate::resolve::link_snapshot(&mut lazy, Some(root), None, &super::project)?;
        lazy.compute_id();
        assert_eq!(serial, lazy);

        let symbol = |name: &str| {
            serial
                .symbols
                .values()
                .find(|symbol| symbol.display_name == name)
                .unwrap()
        };
        for (caller, target, kind) in [
            ("Child.callInherited", "Base.run", EdgeKind::Calls),
            ("Child.callLocal", "Child.callInherited", EdgeKind::Calls),
            ("Child.callTyped", "Base.run", EdgeKind::Calls),
            ("Consumer", "View", EdgeKind::References),
            ("Consumer", "Options", EdgeKind::TypeRef),
        ] {
            let target = &symbol(target).symbol_id;
            assert!(
                symbol(caller)
                    .refs
                    .iter()
                    .any(|edge| &edge.to == target && edge.kind == kind),
                "{caller} -> {target}"
            );
        }
        Ok(())
    }

    #[test]
    fn partition_utf8_paths_keeps_valid_neighbors() {
        let listing = sace_host::GitListing::parse(b"ok.txt\0bad\xffname.txt\0also_ok.txt\0");
        assert_eq!(
            listing.paths.into_iter().collect::<Vec<_>>(),
            ["also_ok.txt", "ok.txt"]
        );
        assert_eq!(listing.non_utf8, 1);
    }
}
