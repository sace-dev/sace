//! Cross-language paths and stylesheet symbol lookup shared by the web bridges.

use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn relative_path(file: &str, path: &str) -> String {
    let joined = if let Some(path) = path.strip_prefix('/') {
        path.to_string()
    } else if let Some((dir, _)) = file.rsplit_once('/') {
        format!("{dir}/{path}")
    } else {
        path.to_string()
    };
    let mut segments = Vec::new();
    for segment in joined.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    segments.join("/")
}

#[derive(Default)]
pub(super) struct Stylesheets<'a> {
    by_path: BTreeMap<&'a str, Sheet<'a>>,
}

#[derive(Default)]
struct Sheet<'a> {
    anchor: Option<&'a SymbolVersion>,
    classes: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

impl<'a> Stylesheets<'a> {
    pub(super) fn build(snapshot: &'a Snapshot) -> Self {
        let mut index = Self::default();
        for container in snapshot.containers.values().filter(|c| c.language == "css") {
            let sheet = index
                .by_path
                .entry(container.path_meta.as_str())
                .or_default();
            for symbol in snapshot.live_symbols_in_container(&container.container_id) {
                if sheet
                    .anchor
                    .is_none_or(|anchor| anchor_order(symbol) < anchor_order(anchor))
                {
                    sheet.anchor = Some(symbol);
                }
                for class in stylesheet_classes(symbol) {
                    sheet
                        .classes
                        .entry(class)
                        .or_default()
                        .insert(&symbol.symbol_id);
                }
            }
        }
        index
    }

    pub(super) fn edges(
        &self,
        path: &str,
        class: Option<&str>,
    ) -> impl Iterator<Item = DependencyEdge> {
        self.by_path
            .get(path)
            .into_iter()
            .flat_map(move |sheet| {
                let class_targets = class
                    .and_then(|name| sheet.classes.get(name))
                    .into_iter()
                    .flatten()
                    .copied();
                let anchor = sheet
                    .anchor
                    .filter(|_| class.is_none())
                    .map(|symbol| symbol.symbol_id.as_str());
                class_targets.chain(anchor)
            })
            .map(|to| DependencyEdge {
                to: to.into(),
                kind: EdgeKind::CrossLangContract,
            })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }
}

pub(super) fn anchor_order(symbol: &SymbolVersion) -> (u64, &str) {
    (symbol.order_rank, &symbol.symbol_id)
}

pub(super) fn stylesheet_classes(symbol: &SymbolVersion) -> impl Iterator<Item = &str> {
    symbol
        .contract
        .surface
        .lines()
        .filter_map(|line| line.strip_prefix("class ."))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Token<'a> {
    Word(&'a str),
    Literal(&'a str),
    Punct(char),
}

/// Shallow tokenization for static declarations; quoted text and comments cannot produce words.
pub(super) fn tokens(mut text: &str) -> impl Iterator<Item = Token<'_>> {
    std::iter::from_fn(move || {
        loop {
            text = text.trim_start();
            if let Some(after) = text.strip_prefix("//") {
                text = after.find('\n').map_or("", |end| &after[end..]);
            } else if let Some(after) = text.strip_prefix("/*") {
                text = after.find("*/").map_or("", |end| &after[end + 2..]);
            } else {
                break;
            }
        }
        let ch = text.chars().next()?;
        if matches!(ch, '\'' | '"' | '`') {
            let after = &text[1..];
            let mut escaped = false;
            for (at, next) in after.char_indices() {
                if next == ch && !escaped {
                    text = &after[at + 1..];
                    return Some(Token::Literal(&after[..at]));
                }
                escaped = next == '\\' && !escaped;
            }
            text = "";
            return Some(Token::Literal(after));
        }
        let end = text.trim_start_matches(super::is_ident_char);
        if end.len() != text.len() {
            let word = &text[..text.len() - end.len()];
            text = end;
            return Some(Token::Word(word));
        }
        text = &text[ch.len_utf8()..];
        Some(Token::Punct(ch))
    })
}

#[derive(Default)]
pub(super) struct Imports {
    bindings: BTreeMap<String, String>,
}

impl Imports {
    pub(super) fn scan<'a>(
        file: &str,
        members: impl IntoIterator<Item = &'a SymbolVersion>,
    ) -> Self {
        let mut imports = Self::default();
        for member in members {
            let mut tokens = tokens(&member.body);
            while let Some(token) = tokens.next() {
                if token == Token::Word("import")
                    && let Some(Token::Word(binding)) = tokens.next()
                    && tokens.next() == Some(Token::Word("from"))
                    && let Some(Token::Literal(path)) = tokens.next()
                    && is_style(path, true)
                {
                    imports
                        .bindings
                        .insert(binding.into(), relative_path(file, path));
                }
            }
        }
        imports
    }

    pub(super) fn edges(
        &self,
        file: &str,
        body: &str,
        sheets: &Stylesheets<'_>,
    ) -> BTreeSet<DependencyEdge> {
        let mut out = BTreeSet::new();
        let mut stream = tokens(body).peekable();
        let mut previous = None;
        while let Some(token) = stream.next() {
            if let Token::Word(word) = token {
                if word == "import"
                    && let Some(path) = stylesheet_literal(stream.peek().copied())
                {
                    out.extend(sheets.edges(&relative_path(file, path), None));
                } else if previous != Some(Token::Punct('.'))
                    && let Some(path) = self.bindings.get(word)
                {
                    let class = match stream.peek() {
                        Some(Token::Punct('.')) => {
                            stream.next();
                            match stream.next() {
                                Some(Token::Word(class)) => Some(class),
                                _ => None,
                            }
                        }
                        Some(Token::Punct('[')) => {
                            stream.next();
                            match stream.next() {
                                Some(Token::Literal(class))
                                    if stream.peek() == Some(&Token::Punct(']')) =>
                                {
                                    Some(class)
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some(class) = class {
                        out.extend(sheets.edges(path, Some(class)));
                    }
                }
            }
            previous = Some(token);
        }
        out
    }
}

fn stylesheet_literal(next: Option<Token<'_>>) -> Option<&str> {
    if let Some(Token::Literal(path)) = next
        && is_style(path, false)
    {
        Some(path)
    } else {
        None
    }
}

/// A script with a stylesheet import can create cross-language edges when its bodies change.
/// Use the same token scanner as the linker, including side-effect imports.
pub fn has_script_stylesheet_imports(snapshot: &Snapshot, container_id: &str) -> bool {
    let Some(container) = snapshot.containers.get(container_id) else {
        return false;
    };
    snapshot
        .live_symbols_in_container(container_id)
        .into_iter()
        .any(|symbol| requests_stylesheet(&container.path_meta, symbol))
}

pub(super) fn requests_stylesheet(path: &str, symbol: &SymbolVersion) -> bool {
    if !symbol.body.contains("import") {
        return false;
    }
    !Imports::scan(path, std::iter::once(symbol))
        .bindings
        .is_empty()
        || {
            let mut stream = tokens(&symbol.body).peekable();
            while let Some(token) = stream.next() {
                if token == Token::Word("import")
                    && stylesheet_literal(stream.peek().copied()).is_some()
                {
                    return true;
                }
            }
            false
        }
}

fn is_style(path: &str, module: bool) -> bool {
    (path.starts_with("./") || path.starts_with("../"))
        && path.rsplit_once('.').is_some_and(|(stem, ext)| {
            matches!(ext, "css" | "scss" | "sass" | "less")
                && (!module || stem.ends_with(".module"))
        })
}

pub(super) fn script(symbol: &SymbolVersion) -> bool {
    matches!(symbol.language.as_str(), "typescript" | "javascript")
}

pub(super) fn edges(snapshot: &Snapshot, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
    if !script(symbol) {
        return BTreeSet::new();
    }
    let Some(container) = snapshot.containers.get(&symbol.container_id) else {
        return BTreeSet::new();
    };
    let sheets = Stylesheets::build(snapshot);
    if sheets.is_empty() {
        return BTreeSet::new();
    }
    let members = snapshot
        .live_symbols_in_container(&symbol.container_id)
        .into_iter()
        .filter(|member| member.symbol_id != symbol.symbol_id)
        .chain(std::iter::once(symbol));
    Imports::scan(&container.path_meta, members).edges(&container.path_meta, &symbol.body, &sheets)
}

pub(super) fn link_all(
    snapshot: &Snapshot,
    updates: &mut BTreeMap<String, BTreeSet<DependencyEdge>>,
) {
    let sheets = Stylesheets::build(snapshot);
    if sheets.is_empty() {
        return;
    }
    for container in snapshot
        .containers
        .values()
        .filter(|c| matches!(c.language.as_str(), "typescript" | "javascript"))
    {
        let members = snapshot.live_symbols_in_container(&container.container_id);
        let imports = Imports::scan(&container.path_meta, members.iter().copied());
        for symbol in members {
            let edges = imports.edges(&container.path_meta, &symbol.body, &sheets);
            if !edges.is_empty() {
                updates
                    .entry(symbol.symbol_id.clone())
                    .or_default()
                    .extend(edges);
            }
        }
    }
}
