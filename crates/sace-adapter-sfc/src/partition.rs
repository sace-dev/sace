use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::path::{Component, Path};

use sace_adapter_css::scan;
use sace_adapter_html::discover::SKIP_DIRS;
use sace_adapter_html::{Dialect, Facts, lexer::Lexed};
use sace_model::{Container, Contract, Snapshot, SymbolVersion, sha256_hex};

use crate::script::script_parts;
use crate::{BlockKind, SfcBlock, SfcDialect, scan_blocks};

#[derive(Debug)]
pub(crate) struct Part {
    pub range: Range<usize>,
    pub significant: usize,
    pub section: &'static str,
    pub kind: &'static str,
    pub namespace: &'static str,
    pub name: String,
    pub surface: String,
    pub exported: bool,
    pub doc: String,
}

impl Part {
    fn region(range: Range<usize>, section: &'static str, kind: &'static str, name: &str) -> Self {
        Self {
            significant: range.start,
            range,
            section,
            kind,
            namespace: "markup",
            name: name.to_owned(),
            surface: String::new(),
            exported: false,
            doc: String::new(),
        }
    }
}

pub(crate) fn parts(path: &str, source: &str) -> Result<Vec<Part>, String> {
    let dialect = SfcDialect::from_path(path).ok_or_else(|| format!("unsupported SFC: {path}"))?;
    let mut parts = Vec::new();
    for block in scan_blocks(path, source)? {
        match block.kind {
            BlockKind::Script
            | BlockKind::ScriptSetup
            | BlockKind::ScriptModule
            | BlockKind::Frontmatter => {
                split_script(&mut parts, source, &block, dialect)?;
            }
            BlockKind::Template if dialect == SfcDialect::Svelte => {
                split_svelte_markup(&mut parts, source, &block);
            }
            _ => parts.push(block_part(source, &block, dialect)),
        }
    }
    Ok(parts)
}

fn section(kind: BlockKind, dialect: SfcDialect) -> &'static str {
    match kind {
        BlockKind::Script if dialect == SfcDialect::Svelte => "instance",
        BlockKind::Script => "script",
        BlockKind::ScriptSetup => "script_setup",
        BlockKind::ScriptModule => "module",
        BlockKind::Frontmatter => "frontmatter",
        BlockKind::Template => "template",
        BlockKind::Style => "style",
        BlockKind::Custom => "custom",
        BlockKind::Trivia => "trivia",
    }
}

fn split_script(
    out: &mut Vec<Part>,
    source: &str,
    block: &SfcBlock,
    dialect: SfcDialect,
) -> Result<(), String> {
    let section = section(block.kind, dialect);
    let start = block.content.start;
    let end = block.content.end;
    let embedded_lang = Lexed::static_attr(&block.attributes, "lang");
    let script_type = Lexed::static_attr(&block.attributes, "type");
    let javascript = embedded_lang.is_none_or(|lang| {
        matches!(
            lang,
            "js" | "javascript"
                | "jsx"
                | "ts"
                | "typescript"
                | "tsx"
                | "mts"
                | "cts"
                | "mjs"
                | "cjs"
        )
    }) && script_type.is_none_or(|kind| {
        matches!(
            kind,
            "module" | "text/javascript" | "application/javascript" | "text/typescript"
        )
    });
    let statements = if javascript {
        script_parts(&source[start..end], embedded_lang, dialect, block.kind)
            .map_err(|error| format!("line {}: {error}", block.lines.start()))?
    } else {
        Vec::new()
    };
    let (open, close) = match (dialect, block.kind) {
        (_, BlockKind::Frontmatter) => ("frontmatter_open", "frontmatter_close"),
        (SfcDialect::Vue, _) => ("vue_script_open", "vue_script_close"),
        _ => ("script_open", "script_close"),
    };
    let open_end = if statements.is_empty() { end } else { start };
    let mut opener = Part::region(block.range.start..open_end, section, open, open);
    opener.surface = attributes_surface(block);
    out.push(opener);
    for statement in statements {
        out.push(Part {
            range: start + statement.range.start..start + statement.range.end,
            significant: start + statement.significant,
            section,
            kind: statement.kind,
            namespace: statement.namespace,
            name: statement.name,
            surface: statement.surface,
            exported: statement.exported,
            doc: statement.doc,
        });
    }
    if end < block.range.end {
        out.push(Part::region(end..block.range.end, section, close, close));
    }
    Ok(())
}

fn block_part(source: &str, block: &SfcBlock, dialect: SfcDialect) -> Part {
    let section = section(block.kind, dialect);
    let kind = match (dialect, block.kind) {
        (SfcDialect::Vue, BlockKind::Template) => "vue_template",
        (SfcDialect::Vue, BlockKind::Style) => "vue_style",
        (SfcDialect::Vue, BlockKind::Custom) => "vue_custom",
        (SfcDialect::Vue, BlockKind::Trivia) => "vue_trivia",
        (SfcDialect::Svelte, BlockKind::Template) => "markup",
        _ => section,
    };
    let mut part = Part::region(
        block.range.clone(),
        section,
        kind,
        block.tag.as_deref().unwrap_or(section),
    );
    let body = &source[block.content.clone()];
    match block.kind {
        BlockKind::Template
            if Lexed::static_attr(&block.attributes, "lang").is_none_or(|lang| lang == "html") =>
        {
            let facts = Facts::of(body, Dialect::Html);
            let tags = Lexed::new(body, Dialect::Html);
            let slots = tags
                .tokens
                .iter()
                .filter_map(|token| {
                    let sace_adapter_html::lexer::Kind::StartTag { name, attrs, .. } = &token.kind
                    else {
                        return None;
                    };
                    (name == "slot").then(|| {
                        format!(
                            "slot {}",
                            Lexed::static_attr(attrs, "name").unwrap_or("default")
                        )
                    })
                })
                .collect::<BTreeSet<_>>();
            part.exported = !slots.is_empty();
            part.surface = slots
                .into_iter()
                .chain(facts.surface)
                .collect::<Vec<_>>()
                .join("\n");
            part.doc = facts.doc;
        }
        BlockKind::Style => {
            let lang = Lexed::static_attr(&block.attributes, "lang").unwrap_or("css");
            let css_dialect = scan::Dialect::from_path(&format!("component.{lang}"));
            if let Some(css_dialect) = css_dialect {
                let parsed = scan::parse(body, css_dialect);
                part.surface = parsed
                    .nodes
                    .iter()
                    .map(|node| scan::normalize(&node.prelude, css_dialect))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join("\n");
            }
        }
        _ => {}
    }
    let attributes = attributes_surface(block);
    if !attributes.is_empty() {
        part.surface = if part.surface.is_empty() {
            attributes
        } else {
            format!("{attributes}\n{}", part.surface)
        };
    }
    part
}

fn attributes_surface(block: &SfcBlock) -> String {
    block
        .attributes
        .iter()
        .map(|attr| {
            attr.value.as_ref().map_or_else(
                || format!("attribute {}", attr.name),
                |value| format!("attribute {}={value}", attr.name),
            )
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every SFC under `root` (the shared [`sace_host::WorkspaceDiscovery`]: Git's view of the work
/// tree inside one, else a walk honouring the root `.gitignore`), skipping the HTML adapter's
/// directories and every dot-directory.
pub(crate) fn discover(root: &Path) -> Result<Vec<String>, String> {
    let listing = sace_host::WorkspaceDiscovery::new(root)
        .select(crate::is_sfc_path)
        .skip_dirs(SKIP_DIRS)
        .skip_hidden_dirs(true)
        .discover()?;
    Ok(listing.paths)
}

/// [`import_paths`] of a root holding only `source` at `path`, read from memory.
pub(crate) fn import_in_memory(path: &str, source: &str) -> Result<Snapshot, String> {
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    if let Some(dialect) = SfcDialect::from_path(path) {
        if !Path::new(path)
            .components()
            .all(|segment| matches!(segment, Component::Normal(_)))
        {
            return Err(format!("unsafe SFC import path `{path}`"));
        }
        let (container, members) = build_file(path, source, dialect);
        symbols.extend(
            members
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol)),
        );
        containers.insert(container.container_id.clone(), container);
    }
    Ok(Snapshot::from_maps(symbols, containers))
}

pub(crate) fn import_paths<'a>(
    root: &Path,
    paths: impl Iterator<Item = &'a str>,
) -> Result<Snapshot, String> {
    let root = sace_host::canonical_plain(root)
        .map_err(|error| format!("cannot open `{}`: {error}", root.display()))?;
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    let paths: Vec<_> = paths.collect::<BTreeSet<_>>().into_iter().collect();
    let extracted = sace_host::parallel_try_map(&paths, |&path| {
        let Some(dialect) = SfcDialect::from_path(path) else {
            return Ok(None);
        };
        if !Path::new(path)
            .components()
            .all(|segment| matches!(segment, Component::Normal(_)))
        {
            return Err(format!("unsafe SFC import path `{path}`"));
        }
        let absolute = root.join(path);
        if !absolute.is_file() {
            return Ok(None);
        }
        if !sace_host::canonical_plain(&absolute).is_ok_and(|file| file.starts_with(&root)) {
            return Err(format!("SFC import path escapes root: `{path}`"));
        }
        let source = fs::read_to_string(&absolute)
            .map_err(|error| format!("cannot read `{path}`: {error}"))?;
        Ok(Some(build_file(path, &source, dialect)))
    })?;
    for (container, members) in extracted.into_iter().flatten() {
        symbols.extend(
            members
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol)),
        );
        containers.insert(container.container_id.clone(), container);
    }
    Ok(Snapshot::from_maps(symbols, containers))
}

fn build_file(path: &str, source: &str, dialect: SfcDialect) -> (Container, Vec<SymbolVersion>) {
    let language = dialect.language();
    let path_hash = sha256_hex(path.as_bytes());
    let mut container = Container::new(
        format!("ctr_{}", &path_hash[..12]),
        language,
        "module",
        path,
        true,
    );
    // Keep malformed files available for byte-exact export and repair.
    let parts = parts(path, source).unwrap_or_else(|error| {
        let mut part = Part::region(0..source.len(), "malformed", "malformed", "malformed");
        part.doc = error;
        vec![part]
    });
    let mut occurrences = BTreeMap::new();
    let mut symbols = Vec::with_capacity(parts.len());
    let mut line = 1_u32;
    for (rank, part) in parts.into_iter().enumerate() {
        let key = format!("{}:{}:{}", part.section, part.namespace, part.name);
        let count = occurrences.entry(key.clone()).or_insert(0_usize);
        *count += 1;
        let symbol_hash = sha256_hex(format!("{path}:{language}:{key}:{count}").as_bytes());
        let symbol_id = format!("sym_{}", &symbol_hash[..12]);
        let name = if *count == 1 {
            part.name
        } else {
            format!("{}:{count}", part.name)
        };
        let source_line =
            line.saturating_add(newlines(&source[part.range.start..part.significant]));
        let body = &source[part.range];
        line = line.saturating_add(newlines(body));
        let mut symbol = SymbolVersion {
            symbol_id,
            alive: true,
            language: language.to_owned(),
            kind: part.kind.to_owned(),
            display_name: name,
            namespace: format!("{}:{}", part.section, part.namespace),
            container_id: container.container_id.clone(),
            parent_id: None,
            visibility: if part.exported { "exported" } else { "private" }.to_owned(),
            body: body.to_owned(),
            doc: part.doc,
            contract: Contract::new(language, part.surface),
            refs: BTreeSet::new(),
            order_rank: u64::try_from(rank + 1)
                .unwrap_or(u64::MAX)
                .saturating_mul(1_000),
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 1,
            source_line: Some(source_line),
        };
        symbol.rehash();
        container.members.push(symbol.symbol_id.clone());
        symbols.push(symbol);
    }
    container.rehash();
    (container, symbols)
}

fn newlines(body: &str) -> u32 {
    u32::try_from(body.matches('\n').count()).unwrap_or(u32::MAX)
}

pub(crate) fn parse_symbol(
    language: &str,
    body: &str,
) -> Result<sace_engine::ParsedSymbol, String> {
    let dialect = SfcDialect::from_language(language)
        .ok_or_else(|| format!("unsupported SFC language `{language}`"))?;
    let trimmed = body.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    let path = format!("symbol.{}", dialect.language());
    let declarations = if trimmed.starts_with('<')
        || (dialect == SfcDialect::Astro && trimmed.starts_with("---"))
        || (dialect == SfcDialect::Svelte && trimmed.starts_with("{#"))
    {
        parts(&path, body)?
            .into_iter()
            .filter(|part| part.section != "trivia" && !body[part.range.clone()].trim().is_empty())
            .collect()
    } else {
        let block = match dialect {
            SfcDialect::Vue => BlockKind::ScriptSetup,
            SfcDialect::Svelte => BlockKind::Script,
            SfcDialect::Astro => BlockKind::Frontmatter,
        };
        let section = section(block, dialect);
        script_parts(body, Some("ts"), dialect, block)?
            .into_iter()
            .map(|statement| Part {
                range: statement.range,
                significant: statement.significant,
                section,
                kind: statement.kind,
                namespace: statement.namespace,
                name: statement.name,
                surface: statement.surface,
                exported: statement.exported,
                doc: statement.doc,
            })
            .collect::<Vec<_>>()
    };
    let [declaration] = declarations.as_slice() else {
        return Err("SFC symbol must contain exactly one declaration or block".to_owned());
    };
    Ok(sace_engine::ParsedSymbol {
        ok: true,
        kind: Some(declaration.kind.to_owned()),
        namespace: Some(format!("{}:{}", declaration.section, declaration.namespace)),
        display_name: Some(declaration.name.clone()),
        visibility: Some(
            if declaration.exported {
                "exported"
            } else {
                "private"
            }
            .to_owned(),
        ),
        contract: Some(Contract::new(language, &declaration.surface)),
        doc: Some(declaration.doc.clone()),
        syntax_error: None,
    })
}

fn split_svelte_markup(out: &mut Vec<Part>, source: &str, block: &SfcBlock) {
    let mut cursor = block.range.start;
    let start = block.content.start;
    for snippet in crate::markup::snippets(&source[block.content.clone()]) {
        let range = start + snippet.range.start..start + snippet.range.end;
        if cursor < range.start {
            out.push(svelte_markup_part(source, block, cursor..range.start));
        }
        cursor = range.end;
        let mut part = svelte_markup_part(source, block, range);
        part.kind = "snippet";
        part.name = snippet.name;
        part.surface = format!("snippet {}", snippet.signature);
        out.push(part);
    }
    if cursor < block.range.end {
        out.push(svelte_markup_part(source, block, cursor..block.range.end));
    }
}

fn svelte_markup_part(source: &str, block: &SfcBlock, range: Range<usize>) -> Part {
    let markup = SfcBlock {
        range: range.clone(),
        content: range,
        ..block.clone()
    };
    block_part(source, &markup, SfcDialect::Svelte)
}
