use crate::{LANGUAGE, boundary, contract, project::class_header_end};
use ruff_python_ast::{Expr, ModModule, PythonVersion, Stmt, StmtClassDef};
use ruff_python_parser::{Mode, ParseOptions, Parsed, parse_unchecked};
use ruff_text_size::{Ranged, TextRange};
use sace_engine::{ParsedSymbol, SyntaxError};
use sace_host::{MemberLayout, cut_children};
use sace_model::{Container, Contract, Snapshot, SymbolVersion, sha256_hex};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn parse(source: &str) -> Option<Parsed<ModModule>> {
    u32::try_from(source.len()).ok()?;
    let options = ParseOptions::from(Mode::Module).with_target_version(PythonVersion::PY314);
    parse_unchecked(source, options).try_into_module()
}

/// Method bodies keep their original indentation. A suite wrapper gives Ruff the same
/// indentation context while keeping source offsets reversible.
pub(crate) fn parse_body(body: &str) -> Option<(String, Parsed<ModModule>, usize)> {
    let parsed = parse(body)?;
    let indented = body
        .lines()
        .find(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .is_some_and(|line| line.starts_with([' ', '\t', '\x0c']));
    if !indented || parsed.has_no_syntax_errors() {
        return Some((body.to_string(), parsed, 0));
    }
    let prefix = "if True:\n";
    let source = format!("{prefix}{body}");
    let parsed = parse(&source)?;
    Some((source, parsed, prefix.len()))
}

pub(crate) fn declarations(module: &ModModule, offset: usize) -> &[Stmt] {
    if offset != 0
        && let [Stmt::If(wrapper)] = module.body.as_slice()
    {
        return &wrapper.body;
    }
    &module.body
}

pub(crate) fn line_of(source: &str, offset: usize) -> u32 {
    u32::try_from(line_starts(source).partition_point(|start| *start <= offset)).unwrap_or(u32::MAX)
}

pub(crate) fn slice(source: &str, range: TextRange) -> &str {
    source
        .get(usize::from(range.start())..usize::from(range.end()))
        .unwrap_or_default()
}

pub(crate) fn statement_start(statement: &Stmt) -> usize {
    let decorators = match statement {
        Stmt::FunctionDef(node) => node.decorator_list.as_slice(),
        Stmt::ClassDef(node) => node.decorator_list.as_slice(),
        _ => &[],
    };
    usize::from(
        decorators
            .first()
            .map_or_else(|| statement.start(), Ranged::start),
    )
}

fn classify(statement: &Stmt) -> (&'static str, Option<&str>) {
    match statement {
        Stmt::FunctionDef(node) => (
            if node.is_async {
                "async_function"
            } else {
                "function"
            },
            Some(node.name.as_str()),
        ),
        Stmt::ClassDef(node) => ("class", Some(node.name.as_str())),
        Stmt::Assign(node) if node.targets.len() == 1 => match node.targets.first() {
            Some(Expr::Name(name)) => ("variable", Some(name.id.as_str())),
            _ => ("statement", None),
        },
        Stmt::AnnAssign(node) if matches!(node.target.as_ref(), Expr::Name(_)) => (
            "variable",
            node.target.as_name_expr().map(|name| name.id.as_str()),
        ),
        Stmt::TypeAlias(node) => (
            "type_alias",
            node.name.as_name_expr().map(|name| name.id.as_str()),
        ),
        Stmt::Import(_) | Stmt::ImportFrom(_) => ("import", None),
        _ => ("statement", None),
    }
}

fn docstring(body: &[Stmt]) -> String {
    let Some(Stmt::Expr(stmt)) = body.first() else {
        return String::new();
    };
    let Some(text) = stmt.value.as_string_literal_expr() else {
        return String::new();
    };
    let raw = text.value.to_str().replace('\t', "        ");
    let mut lines = raw.lines();
    let first = lines.next().unwrap_or_default().trim();
    let tail: Vec<_> = lines.collect();
    let indent = tail
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or_default();
    std::iter::once(first)
        .chain(
            tail.into_iter()
                .map(|line| line.get(indent..).unwrap_or_default()),
        )
        .filter(|line| !line.contains("@sace-contract"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

#[derive(Debug)]
pub(crate) struct Facts {
    pub(crate) kind: &'static str,
    pub(crate) name: Option<String>,
    pub(crate) surface: String,
    pub(crate) doc: String,
}

impl Facts {
    pub(crate) fn of(source: &str, statement: &Stmt) -> Self {
        let (kind, name) = classify(statement);
        Self {
            kind,
            name: name.map(ToOwned::to_owned),
            surface: {
                let native = contract::surface(source, statement, name.unwrap_or_default());
                if kind == "import" {
                    native
                } else {
                    boundary::append(native, std::slice::from_ref(statement))
                }
            },
            doc: match statement {
                Stmt::FunctionDef(node) => docstring(&node.body),
                Stmt::ClassDef(node) => docstring(&node.body),
                _ => String::new(),
            },
        }
    }

    fn opaque() -> Self {
        Self {
            kind: "unparsed",
            name: None,
            surface: "<unparsed>".into(),
            doc: String::new(),
        }
    }

    pub(crate) fn parse_one(body: &str) -> Result<ParsedSymbol, String> {
        let (source, parsed, offset) =
            parse_body(body).ok_or("Python symbol exceeds Ruff's byte limit")?;
        if let Some(error) = parsed.errors().first() {
            return Ok(ParsedSymbol {
                syntax_error: Some(SyntaxError {
                    line: line_of(&source, usize::from(error.location.start()))
                        .saturating_sub(u32::from(offset != 0)),
                    message: error.to_string(),
                }),
                ..ParsedSymbol::default()
            });
        }
        if !parsed.has_no_syntax_errors() {
            return Err("Python symbol uses syntax newer than Python 3.14".into());
        }
        let statements = declarations(parsed.syntax(), offset);
        let facts = if let [statement] = statements {
            Self::of(&source, statement)
        } else {
            Self {
                kind: "statement",
                name: None,
                surface: boundary::append("...".into(), statements),
                doc: String::new(),
            }
        };
        Ok(ParsedSymbol {
            ok: true,
            kind: Some(facts.kind.into()),
            namespace: Some("value".into()),
            visibility: Some(visibility(facts.name.as_deref().unwrap_or("_")).into()),
            display_name: facts.name,
            contract: Some(Contract::new(LANGUAGE, facts.surface)),
            doc: Some(facts.doc),
            syntax_error: None,
        })
    }
}

fn visibility(name: &str) -> &'static str {
    if name.starts_with('_') {
        "private"
    } else {
        "exported"
    }
}

pub(crate) fn path_slug(path: &str) -> String {
    let stem = path.strip_suffix(".py").unwrap_or(path);
    let mut slug = String::new();
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            slug.push(ch);
        } else if !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let slug = slug.trim_matches('_');
    if slug.is_empty() {
        "x".into()
    } else {
        slug.into()
    }
}

fn name_slug(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn is_header(statement: &Stmt, index: usize) -> bool {
    matches!(statement, Stmt::Import(_) | Stmt::ImportFrom(_))
        || (index == 0
            && matches!(statement, Stmt::Expr(node) if node.value.is_string_literal_expr()))
}

#[derive(Debug, Clone, Copy)]
struct SourceRange {
    start: usize,
    end: usize,
    declaration_start: usize,
}

#[derive(Debug)]
struct ModuleBuilder<'a> {
    path: &'a str,
    slug: String,
    lines: Vec<usize>,
    source: &'a str,
    container: Container,
    symbols: Vec<SymbolVersion>,
    taken: &'a mut BTreeSet<String>,
    counts: BTreeMap<String, usize>,
    top_rank: u64,
}

impl<'a> ModuleBuilder<'a> {
    fn new(path: &'a str, source: &'a str, taken: &'a mut BTreeSet<String>) -> Self {
        let digest = sha256_hex(path.as_bytes());
        let id = format!("ctr_{}", digest.get(..12).unwrap_or(&digest));
        let kind = if path.rsplit('/').next() == Some("__init__.py") {
            "package"
        } else {
            "module"
        };
        Self {
            path,
            slug: path_slug(path),
            lines: line_starts(source),
            source,
            container: Container::new(id, LANGUAGE, kind, path, true),
            symbols: Vec::new(),
            taken,
            counts: BTreeMap::new(),
            top_rank: 0,
        }
    }

    fn import(mut self, parsed: Option<&Parsed<ModModule>>) -> (Container, Vec<SymbolVersion>) {
        if let Some(parsed) = parsed {
            self.partition(parsed);
        } else {
            self.add(
                None,
                SourceRange {
                    start: 0,
                    end: self.source.len(),
                    declaration_start: 0,
                },
            );
        }
        self.container.rehash();
        (self.container, self.symbols)
    }

    fn partition(&mut self, parsed: &Parsed<ModModule>) {
        let statements = &parsed.syntax().body;
        let mut ranges: Vec<_> = statements
            .iter()
            .map(|statement| {
                let declaration_start = statement_start(statement);
                (self.leading_comments(declaration_start), declaration_start)
            })
            .collect();
        for index in 1..ranges.len() {
            let previous_end = usize::from(statements[index - 1].end());
            ranges[index].0 = ranges[index].0.max(previous_end).min(ranges[index].1);
        }
        let errors = parsed.errors();
        let has_error = |start: usize, end: usize| {
            errors.iter().any(|error| {
                let offset = usize::from(error.location.start());
                start <= offset && offset <= end
            })
        };
        let header_count = statements
            .iter()
            .enumerate()
            .take_while(|(index, stmt)| {
                is_header(stmt, *index) && !has_error(ranges[*index].1, usize::from(stmt.end()))
            })
            .count();
        let header_end = ranges
            .get(header_count)
            .map_or(self.source.len(), |range| range.0);
        if statements.is_empty() && !errors.is_empty() {
            self.add(
                None,
                SourceRange {
                    start: 0,
                    end: self.source.len(),
                    declaration_start: 0,
                },
            );
            return;
        }
        if let Some(header) = self
            .source
            .get(..header_end)
            .filter(|text| !text.is_empty())
        {
            self.container.external_imports.push(header.into());
        }
        for index in header_count..statements.len() {
            let (start, declaration_start) = ranges[index];
            let end = ranges
                .get(index + 1)
                .map_or(self.source.len(), |range| range.0);
            if start >= end {
                continue;
            }
            let statement = &statements[index];
            let valid = !has_error(declaration_start, usize::from(statement.end()));
            self.add(
                valid.then_some(statement),
                SourceRange {
                    start,
                    end,
                    declaration_start,
                },
            );
        }
    }

    fn leading_comments(&self, start: usize) -> usize {
        let Some(prefix) = self.source.get(..start) else {
            return start;
        };
        if !prefix.ends_with(['\n', '\r']) {
            return start;
        }
        let mut start = start;
        for line in prefix.lines().rev() {
            let comment = line.trim_start();
            if !comment.starts_with('#') || comment.starts_with("#!") || comment.contains("coding:")
            {
                break;
            }
            let without_line = self
                .source
                .get(..start)
                .unwrap_or_default()
                .trim_end_matches(['\r', '\n']);
            start = without_line.len().saturating_sub(line.len());
        }
        start
    }

    fn add(&mut self, statement: Option<&Stmt>, range: SourceRange) {
        self.top_rank = self.top_rank.saturating_add(1);
        let facts = statement.map_or_else(Facts::opaque, |stmt| Facts::of(self.source, stmt));
        let fallback = if facts.kind == "import" {
            "__import"
        } else {
            "__stmt"
        };
        let name = facts
            .name
            .clone()
            .unwrap_or_else(|| format!("{fallback}_{}", self.top_rank));
        let display = self.unique_display(&name, "value");
        let id = self.unique_id(&display);
        let first_child = self.container.members.len();
        let body = if let Some(Stmt::ClassDef(class)) = statement {
            self.class_body(&id, class, &range)
        } else {
            self.source
                .get(range.start..range.end)
                .unwrap_or_default()
                .to_string()
        };
        let symbol = self.symbol(id, display, facts, body, range.declaration_start, None);
        self.container.members.push(symbol.symbol_id.clone());
        self.symbols.push(symbol);
        // Children were collected while rendering the parent. Keep the outline parent-first.
        self.container.members[first_child..].rotate_right(1);
    }

    /// Cut every method that sits on its own lines out of the class text (see
    /// `crate::project`): the class keeps its own statements, each method becomes a child
    /// whose `order_rank` is its structural slot. A class whose methods cannot be slotted keeps
    /// them inline.
    fn class_body(&mut self, parent: &str, class: &StmtClassDef, range: &SourceRange) -> String {
        let text = self.source.get(range.start..range.end).unwrap_or_default();
        let mut cuts = Vec::new();
        let mut own = Vec::new();
        let mut methods = Vec::new();
        for statement in &class.body {
            let start = statement_start(statement);
            let end = usize::from(statement.end());
            let line_start = self
                .source
                .get(..start)
                .and_then(|before| before.rfind(['\n', '\r']))
                .map_or(0, |index| index + 1);
            let indent = self.source.get(line_start..start).unwrap_or_default();
            let own_lines = !indent.is_empty()
                && indent
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\x0c'))
                && line_start >= range.start;
            match statement {
                Stmt::FunctionDef(method) if own_lines => {
                    // The method's whole lines, up to (not including) the line break that ends
                    // its last line: a trailing comment there belongs to the method.
                    let line_end = self
                        .source
                        .get(end..range.end)
                        .and_then(|rest| rest.find(['\n', '\r']))
                        .map_or(range.end, |index| end + index);
                    cuts.push(line_start - range.start..line_end - range.start);
                    methods.push((statement, method));
                }
                _ => own.push(start.saturating_sub(range.start)..end.saturating_sub(range.start)),
            }
        }
        let layout = MemberLayout {
            region: class_header_end(class).saturating_sub(range.start)..text.len(),
            own,
        };
        let Some(cut) = cut_children(text, &layout, &cuts) else {
            return text.to_string();
        };
        for (((statement, method), span), rank) in methods.into_iter().zip(&cuts).zip(cut.ranks) {
            let display = self.unique_display(method.name.as_str(), parent);
            let id = self.unique_id(&format!("{}__{display}", class.name.as_str()));
            let mut facts = Facts::of(self.source, statement);
            facts.kind = if method.is_async {
                "async_method"
            } else {
                "method"
            };
            let body = text.get(span.clone()).unwrap_or_default().to_string();
            let mut symbol = self.symbol(
                id.clone(),
                display,
                facts,
                body,
                statement_start(statement),
                Some(parent),
            );
            symbol.order_rank = rank;
            symbol.rehash();
            self.container.members.push(id);
            self.symbols.push(symbol);
        }
        cut.reduced
    }

    fn unique_display(&mut self, name: &str, namespace: &str) -> String {
        let count = self
            .counts
            .entry(format!("{namespace}:{name}"))
            .or_default();
        let name = if *count == 0 {
            name.to_string()
        } else {
            format!("{name}#{count}")
        };
        *count += 1;
        name
    }

    fn unique_id(&mut self, display: &str) -> String {
        let base = format!("sym_py_{}__{}", self.slug, name_slug(display));
        if self.taken.insert(base.clone()) {
            return base;
        }
        let hash = sha256_hex(format!("{}:value:{display}", self.path).as_bytes());
        let suffix = hash.get(..10).unwrap_or(&hash);
        let unique = format!("{base}_{suffix}");
        if self.taken.insert(unique.clone()) {
            return unique;
        }
        let mut index = 2;
        loop {
            let candidate = format!("{unique}_{index}");
            if self.taken.insert(candidate.clone()) {
                return candidate;
            }
            index += 1;
        }
    }

    fn symbol(
        &self,
        id: String,
        display: String,
        facts: Facts,
        body: String,
        start: usize,
        parent: Option<&str>,
    ) -> SymbolVersion {
        let mut symbol = SymbolVersion {
            symbol_id: id,
            alive: true,
            language: LANGUAGE.into(),
            kind: facts.kind.into(),
            display_name: display,
            namespace: parent.unwrap_or("value").into(),
            container_id: self.container.container_id.clone(),
            parent_id: parent.map(ToOwned::to_owned),
            visibility: visibility(facts.name.as_deref().unwrap_or("_")).into(),
            contract: Contract::new(LANGUAGE, facts.surface),
            body,
            doc: facts.doc,
            refs: BTreeSet::new(),
            order_rank: self.top_rank,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: Some(
                u32::try_from(self.lines.partition_point(|offset| *offset <= start))
                    .unwrap_or(u32::MAX),
            ),
        };
        symbol.rehash();
        symbol
    }
}

pub(crate) fn import_texts<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<Snapshot, String> {
    let files: BTreeMap<_, _> = files.into_iter().collect();
    let files: Vec<_> = files.into_iter().collect();
    let modules = sace_host::parallel_map(&files, |(_, source)| parse(source))?;
    // Assign IDs in path order because files can share a readable symbol ID prefix.
    let mut snapshot = Snapshot::default();
    let mut taken = BTreeSet::new();
    for ((path, source), parsed) in files.into_iter().zip(modules) {
        let (container, symbols) =
            ModuleBuilder::new(path, source, &mut taken).import(parsed.as_ref());
        snapshot
            .containers
            .insert(container.container_id.clone(), container);
        for symbol in symbols {
            snapshot.symbols.insert(symbol.symbol_id.clone(), symbol);
        }
    }
    snapshot.compute_id();
    Ok(snapshot)
}

fn line_starts(source: &str) -> Vec<usize> {
    let bytes = source.as_bytes();
    let mut starts = vec![0];
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' || (byte == b'\r' && bytes.get(index + 1) != Some(&b'\n')) {
            starts.push(index + 1);
        }
    }
    starts
}
