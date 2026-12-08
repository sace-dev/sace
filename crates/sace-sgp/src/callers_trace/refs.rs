//! `callers` on a snapshot matching `main`, using the language server's reference oracle: where the target's
//! identifiers are declared in the committed file, which symbol encloses each reference, and
//! exact file lines for both (a symbol body starts at its doc comment, above its declaration).

use super::disk_matches_snapshot_path;
use crate::SgpServer;
use crate::graph_audit::{LspConfirmContext, lookup_container_and_members};
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_model::{EdgeKind, Snapshot, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// `source` with comments and quoted strings replaced by `width(c)` spaces per character;
/// newlines (and template literals) are kept.
pub(super) fn blank_non_code(source: &str, width: fn(char) -> usize) -> String {
    let mut out = String::with_capacity(source.len());
    let blank = |out: &mut String, c: char| match c {
        '\n' => out.push(c),
        _ => out.extend(std::iter::repeat_n(' ', width(c))),
    };
    let mut chars = source.chars().peekable();
    // The open construct: `/` line comment, `*` block comment, else the quote character.
    let mut open: Option<char> = None;
    while let Some(c) = chars.next() {
        match open {
            None if c == '/' && matches!(chars.peek(), Some('/' | '*')) => {
                open = chars.next();
                blank(&mut out, c);
                blank(&mut out, ' ');
            }
            None => {
                open = matches!(c, '"' | '\'' | '`').then_some(c);
                out.push(c);
            }
            Some('*') if c == '*' && chars.peek() == Some(&'/') => {
                chars.next();
                blank(&mut out, c);
                blank(&mut out, ' ');
                open = None;
            }
            Some('/' | '"' | '\'') if c == '\n' => {
                out.push(c);
                open = None;
            }
            Some('/' | '*') => blank(&mut out, c),
            Some(quote) if c == quote => {
                out.push(c);
                open = None;
            }
            Some('`') => out.push(c),
            Some(_) => {
                blank(&mut out, c);
                if c == '\\'
                    && let Some(escaped) = chars.next()
                {
                    blank(&mut out, escaped);
                }
            }
        }
    }
    out
}

/// Whether a character continues an identifier.
const IDENT: fn(char) -> bool = |c| c.is_alphanumeric() || c == '_' || c == '$';

/// Byte offsets where `name` occurs in `line` as a whole identifier.
pub(super) fn ident_offsets<'a>(line: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    line.match_indices(name).filter_map(move |(at, _)| {
        let before = line[..at].chars().next_back();
        let after = line[at + name.len()..].chars().next();
        (!name.is_empty() && !before.is_some_and(IDENT) && !after.is_some_and(IDENT)).then_some(at)
    })
}

/// A committed container's projected file and the bytes each live member covers in it.
pub(super) struct FileView {
    text: String,
    /// `text` with comments and strings blanked, byte for byte.
    code: String,
    members: BTreeMap<SymbolId, SymbolVersion>,
    spans: Vec<(SymbolId, Range<usize>)>,
}

impl FileView {
    pub(super) fn load(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        path: &str,
    ) -> Result<Option<Self>, String> {
        let Some((mut ctr, members)) = lookup_container_and_members(store, snap_id, None, path)?
        else {
            return Ok(None);
        };
        let ids: Vec<SymbolId> = members.iter().map(|sv| sv.symbol_id.clone()).collect();
        ctr.members.clone_from(&ids);
        let (cid, file) = (ctr.container_id.clone(), ctr.path_meta.clone());
        let mut mini = Snapshot::default();
        mini.containers.insert(cid.clone(), ctr);
        mini.symbols
            .extend(ids.into_iter().zip(members.iter().cloned()));
        let Ok(mut projected) = adapter.project_container(&mini, &cid) else {
            return Ok(None);
        };
        let Some(text) = projected.files.remove(&file) else {
            return Ok(None);
        };
        let mut spans: Vec<(SymbolId, Range<usize>)> = projected
            .maps
            .remove(&file)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|e| Some((e.symbol_id?, e.start_byte..e.end_byte.min(text.len()))))
            .collect();
        if spans.is_empty() {
            // No symbol map: bodies appear verbatim, in member order.
            let mut cursor = 0;
            for sv in &members {
                if let Some(at) = text.get(cursor..).and_then(|rest| rest.find(&sv.body)) {
                    let start = cursor + at;
                    cursor = start + sv.body.len();
                    spans.push((sv.symbol_id.clone(), start..cursor));
                }
            }
        }
        Ok(Some(Self {
            code: blank_non_code(&text, char::len_utf8),
            text,
            members: mini.symbols,
            spans,
        }))
    }

    fn line_of(&self, byte: usize) -> usize {
        // One piece per line up to and including the one `byte` is on.
        self.text.as_bytes()[..byte.min(self.text.len())]
            .split(|&b| b == b'\n')
            .count()
    }

    fn line_start(&self, byte: usize) -> usize {
        self.text.as_bytes()[..byte.min(self.text.len())]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |at| at + 1)
    }

    fn spans_of<'a>(&'a self, sid: &'a str) -> impl Iterator<Item = &'a Range<usize>> {
        self.spans
            .iter()
            .filter(move |(id, _)| id == sid)
            .map(|(_, range)| range)
    }

    /// First and last file line of `sid`'s body.
    pub(super) fn lines_of(&self, sid: &str) -> Option<(usize, usize)> {
        let start = self.spans_of(sid).map(|r| r.start).min()?;
        let end = self.spans_of(sid).map(|r| r.end).max()?;
        Some((
            self.line_of(start),
            self.line_of(end.saturating_sub(1).max(start)),
        ))
    }

    /// The innermost real declaration whose body, doc comment included, covers file line `line`.
    pub(super) fn symbol_on_line(&self, line: usize) -> Option<&SymbolVersion> {
        self.spans
            .iter()
            .filter(|(_, range)| {
                let last = range.end.saturating_sub(1).max(range.start);
                (self.line_of(range.start)..=self.line_of(last)).contains(&line)
            })
            .filter_map(|(id, range)| Some((range.len(), self.members.get(id)?)))
            .filter(|(_, sv)| !matches!(sv.kind.as_str(), "trivia" | "import" | "reexport"))
            .min_by_key(|(len, _)| *len)
            .map(|(_, sv)| sv)
    }

    /// `(first line, code)` of each span of `sid`, keeping file columns (UTF-16).
    pub(super) fn segments(&self, sid: &str) -> Vec<(usize, String)> {
        self.spans_of(sid)
            .filter_map(|range| {
                let lead = self.text.get(self.line_start(range.start)..range.start)?;
                let mut segment = " ".repeat(lead.encode_utf16().count());
                segment.push_str(&blank_non_code(
                    self.text.get(range.clone())?,
                    char::len_utf16,
                ));
                Some((self.line_of(range.start), segment))
            })
            .collect()
    }

    /// The innermost real declaration covering `byte`.
    fn symbol_at(&self, byte: usize) -> Option<&SymbolVersion> {
        self.spans
            .iter()
            .filter(|(_, range)| range.contains(&byte))
            .filter_map(|(id, range)| Some((range.len(), self.members.get(id)?)))
            .filter(|(_, sv)| !matches!(sv.kind.as_str(), "trivia" | "import" | "reexport"))
            .min_by_key(|(len, _)| *len)
            .map(|(_, sv)| sv)
    }
}

/// A declaration identifier whose references are callers of the target.
struct Probe {
    line: usize,
    character: usize,
    name: String,
    /// A member of the target (property, parameter property): only calls of it count.
    calls_only: bool,
    /// A member of an object or inline type literal, whose references include every use of an
    /// interface typing it: each must also resolve back into the target.
    confirm: bool,
}

/// Identifiers and single punctuation characters of `code[range]`, with their byte offsets.
fn tokens(code: &str, range: &Range<usize>) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut in_ident = false;
    for (at, c) in code.get(range.clone()).unwrap_or_default().char_indices() {
        let ident = IDENT(c) || c == '#';
        if ident
            && in_ident
            && let Some((_, last)) = out.last_mut()
        {
            last.push(c);
        } else if !c.is_whitespace() {
            out.push((range.start + at, c.to_string()));
        }
        in_ident = ident;
    }
    out
}

/// Index of the `)` closing the `(` at `open`.
fn closing_paren(toks: &[(usize, String)], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, (_, tok)) in toks.iter().enumerate().skip(open) {
        match tok.as_str() {
            "(" => depth += 1,
            ")" => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

const MEMBER_MODIFIERS: [&str; 8] = [
    "public",
    "private",
    "protected",
    "readonly",
    "static",
    "declare",
    "override",
    "accessor",
];

/// Whether `toks[i]` declares a member callers can invoke through the symbol of `kind`: any
/// property of a type, interface or class, and inside every other symbol the function-valued
/// members of its object literals and inline type literals (`options: { onError: () => void }`).
fn declares_member(view: &FileView, kind: &str, toks: &[(usize, String)], i: usize) -> bool {
    let tok = |j: usize| toks.get(j).map_or("", |(_, t)| t.as_str());
    let name = tok(i);
    let reserved = [
        "if", "for", "while", "switch", "catch", "function", "return", "new",
    ];
    if !name.starts_with(|c: char| c.is_alphabetic() || matches!(c, '_' | '$' | '#'))
        || MEMBER_MODIFIERS.contains(&name)
        || reserved.contains(&name)
    {
        return false;
    }
    let mut first = i;
    while first > 0 && MEMBER_MODIFIERS.contains(&tok(first - 1)) {
        first -= 1;
    }
    let previous = first.checked_sub(1).map_or("", tok);
    let starts_line = toks.get(first).is_some_and(|(at, _)| {
        view.code
            .get(view.line_start(*at)..*at)
            .is_some_and(|lead| lead.trim().is_empty())
    });
    let next = if matches!(tok(i + 1), "?" | "!") {
        i + 2
    } else {
        i + 1
    };
    let separated = matches!(previous, "{" | "," | ";");
    let own = match kind {
        "type" | "interface" => (separated || starts_line) && matches!(tok(next), ":" | "(" | "<"),
        "class" => (separated || starts_line) && matches!(tok(next), ":" | "="),
        _ => false,
    };
    own || (separated
        && match tok(next) {
            ":" => {
                matches!(tok(next + 1), "(" | "<" | "async" | "function")
                    || (tok(next + 2) == "=" && tok(next + 3) == ">")
            }
            "(" => closing_paren(toks, next).is_some_and(|end| matches!(tok(end + 1), "{" | ":")),
            _ => false,
        })
}

/// Indices of the parameter properties declared by the `constructor` in `toks`.
fn parameter_properties(toks: &[(usize, String)]) -> Vec<usize> {
    let Some(open) = toks
        .windows(2)
        .position(|w| w[0].1 == "constructor" && w[1].1 == "(")
        .map(|at| at + 1)
    else {
        return Vec::new();
    };
    let end = closing_paren(toks, open).unwrap_or(toks.len());
    (open + 1..end)
        .filter(|&i| {
            MEMBER_MODIFIERS.contains(&toks[i - 1].1.as_str())
                && !MEMBER_MODIFIERS.contains(&toks[i].1.as_str())
        })
        .collect()
}

/// The target's own declaration identifier, then every member of it that callers invoke
/// without naming the target (`this.deps.now()`, `this.canMutate()`).
fn declaration_probes(view: &FileView, target: &SymbolVersion) -> Vec<Probe> {
    /// Most members of one target queried for references.
    const MAX_MEMBER_PROBES: usize = 256;
    let full = target.display_name.as_str();
    let mut name = full.rsplit('.').next().unwrap_or(full);
    // Drop the `#N` suffix of a repeated declaration name (`#private` names keep theirs).
    if let Some((base, n)) = name.rsplit_once('#')
        && !base.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit())
    {
        name = base;
    }
    let toks: Vec<(usize, String)> = view
        .spans_of(&target.symbol_id)
        .flat_map(|range| tokens(&view.code, range))
        .collect();
    let declares = matches!(target.kind.as_str(), "type" | "interface" | "class")
        || (target.kind == "method" && name == "constructor");
    let probe = |at: usize, name: &str, calls_only: bool| Probe {
        line: view.line_of(at),
        character: view
            .text
            .get(view.line_start(at)..at)
            .map_or(0, |lead| lead.encode_utf16().count()),
        name: name.to_owned(),
        calls_only,
        confirm: calls_only && !declares,
    };
    let primary = toks.iter().position(|(_, t)| t == name);
    let mut probes: Vec<Probe> = primary
        .map(|i| probe(toks[i].0, name, false))
        .into_iter()
        .collect();
    let mut members: Vec<usize> = (0..toks.len())
        .filter(|&i| declares_member(view, &target.kind, &toks, i))
        .collect();
    if target.kind == "method" && name == "constructor" {
        members.extend(parameter_properties(&toks));
        members.sort_unstable();
        members.dedup();
    }
    probes.extend(
        members
            .into_iter()
            .filter(|&i| Some(i) != primary)
            .take(MAX_MEMBER_PROBES)
            .map(|i| probe(toks[i].0, &toks[i].1, true)),
    );
    probes
}

/// Whether the identifier at `at` of `line` is invoked as a member (`x.name(`, `x?.name?.(`).
fn is_member_call(line: &str, at: usize, name: &str) -> bool {
    let after = line.get(at + name.len()..).unwrap_or_default().trim_start();
    line[..at].trim_end().ends_with('.')
        && ["(", "<", "?.(", "!("]
            .iter()
            .any(|open| after.starts_with(open))
}

/// Whether the identifier at `at` of `line` declares an object member (`find: ..`,
/// `find(key) {`) rather than referring to anything.
fn is_member_declaration(line: &str, at: usize, name: &str) -> bool {
    let before = line[..at].trim_end();
    let before = before.strip_suffix("async").map_or(before, str::trim_end);
    if !(before.is_empty() || before.ends_with(['{', ',', ';'])) {
        return false;
    }
    let after = line.get(at + name.len()..).unwrap_or_default().trim_start();
    if after.starts_with(':') || after.starts_with("?:") {
        return true;
    }
    let toks = tokens(after, &(0..after.len()));
    after.starts_with('(')
        && closing_paren(&toks, 0).is_some_and(|end| match toks.get(end + 1) {
            Some((_, next)) if next == "{" => true,
            Some((at, next)) => next == ":" && after[*at..].contains('{'),
            None => false,
        })
}

/// A symbol the language server reports as referring to the target.
struct ReferenceCaller {
    sv: SymbolVersion,
    path: String,
    /// The member (or target) name referenced.
    name: String,
    /// `(line, UTF-16 column)` of the referring identifier.
    at: (usize, usize),
    site: Value,
}

/// The enclosing symbol of a reference to `probe` at `line` of `view`, with its call site.
fn enclosing_caller(
    view: &FileView,
    path: &str,
    line: usize,
    probe: &Probe,
) -> Option<ReferenceCaller> {
    let start: usize = view
        .text
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let code = view.code.get(start..)?.lines().next()?;
    // @sace-calls is_member_declaration
    let named = ident_offsets(code, &probe.name).find(|&at| {
        !is_member_declaration(code, at, &probe.name)
            && (!probe.calls_only || is_member_call(code, at, &probe.name))
    });
    let at = match named {
        Some(at) => at,
        // The line refers to the target by another name (an import alias).
        None if !probe.calls_only && ident_offsets(code, &probe.name).next().is_none() => {
            code.find(|c: char| !c.is_whitespace())?
        }
        None => return None,
    };
    let text = view.text.get(start..)?.lines().next()?;
    // @sace-calls symbol_at
    let sv = view.symbol_at(start + at)?;
    let (body_start, _) = view.lines_of(&sv.symbol_id)?;
    Some(ReferenceCaller {
        sv: sv.clone(),
        path: path.to_owned(),
        name: probe.name.clone(),
        at: (line, text.get(..at)?.encode_utf16().count()),
        site: json!({
            "line": line.saturating_sub(body_start) + 1,
            "file_line": line,
            "text": text.trim(),
        }),
    })
}

/// Whether the server resolves the referring identifier to a declaration outside the target,
/// whose body spans `target_lines`.
fn resolves_elsewhere(
    ctx: &LspConfirmContext<'_>,
    target_lines: Option<(usize, usize)>,
    caller: &ReferenceCaller,
) -> bool {
    let (line, character) = caller.at;
    ctx.adapter
        .resolve_definition_on_main(&ctx.target.language, &caller.path, line, character)
        .is_some_and(|(path, declared)| {
            Some(path.trim_start_matches("./")) != ctx.target_path
                || !target_lines.is_some_and(|(start, end)| (start..=end).contains(&declared))
        })
}

/// Callers of `ctx.target` found by the adapter's `main` reference oracle, one per enclosing
/// symbol (the target itself only for references off its declaration lines). Empty when there is
/// no oracle or disk differs from the snapshot, leaving the candidate path to answer.
fn reference_callers(ctx: &LspConfirmContext<'_>) -> Result<Vec<ReferenceCaller>, String> {
    let Some(target_path) = ctx.target_path else {
        return Ok(Vec::new());
    };
    // Ask before reading or projecting anything: most languages have no oracle.
    let oracle = ctx
        .adapter
        .resolve_references_on_main(&ctx.target.language, target_path, 0, 0);
    let mut disk: BTreeMap<String, bool> = BTreeMap::new();
    if oracle.is_none() || !disk_matches_snapshot_path(ctx, target_path, &mut disk)? {
        return Ok(Vec::new());
    }
    let load = |path: &str| FileView::load(ctx.store, ctx.adapter, ctx.snap_id, path);
    let Some(target_view) = load(target_path)? else {
        return Ok(Vec::new());
    };
    let probes = declaration_probes(&target_view, ctx.target);
    let target_lines = target_view.lines_of(&ctx.target.symbol_id);
    let mut views: BTreeMap<String, Option<FileView>> = BTreeMap::new();
    let mut found: BTreeMap<SymbolId, ReferenceCaller> = BTreeMap::new();
    for probe in &probes {
        let Some(references) = ctx.adapter.resolve_references_on_main(
            &ctx.target.language,
            target_path,
            probe.line,
            probe.character,
        ) else {
            continue;
        };
        for (raw_path, line) in references {
            let path = raw_path.trim_start_matches("./").replace('\\', "/");
            if !views.contains_key(&path) {
                let view = if disk_matches_snapshot_path(ctx, &path, &mut disk)? {
                    load(&path)?
                } else {
                    None
                };
                views.insert(path.clone(), view);
            }
            let Some(Some(view)) = views.get(&path) else {
                continue;
            };
            let Some(caller) = enclosing_caller(view, &path, line, probe) else {
                continue;
            };
            // @sace-calls resolves_elsewhere
            if probe.confirm && resolves_elsewhere(ctx, target_lines, &caller) {
                continue;
            }
            let declaration =
                path == target_path && probes.iter().any(|p| !p.calls_only && p.line == line);
            if caller.sv.symbol_id != ctx.target.symbol_id || !declaration {
                found.entry(caller.sv.symbol_id.clone()).or_insert(caller);
            }
        }
    }
    Ok(found.into_values().collect())
}

/// List every reference caller not already in `list` (provenance `lsp`) and return their ids.
pub(super) fn append_reference_callers(
    ctx: &LspConfirmContext<'_>,
    reads: &mut BTreeSet<SymbolId>,
    list: &mut Vec<Value>,
) -> Result<BTreeSet<SymbolId>, String> {
    let listed: BTreeSet<String> = list
        .iter()
        .filter_map(|c| c["symbol_id"].as_str().map(str::to_owned))
        .collect();
    let mut callers = reference_callers(ctx)?;
    callers.retain(|c| !listed.contains(&c.sv.symbol_id));
    let refs: Vec<&SymbolVersion> = callers.iter().map(|c| &c.sv).collect();
    let locs = SgpServer::hit_locations(ctx.store, ctx.adapter, ctx.snap_id, &refs)?;
    let target_id = &ctx.target.symbol_id;
    let mut added = BTreeSet::new();
    for caller in callers {
        let sv = &caller.sv;
        reads.insert(sv.symbol_id.clone());
        added.insert(sv.symbol_id.clone());
        let edge_kinds: BTreeSet<EdgeKind> = sv
            .refs
            .iter()
            .filter(|edge| {
                edge.to == *target_id
                    || edge
                        .decode_unresolved_member_call()
                        .is_some_and(|(method, _)| method == caller.name)
            })
            .map(|edge| edge.kind.clone())
            .collect();
        list.push(json!({
            "symbol_id": sv.symbol_id,
            "name": sv.display_name,
            "container_id": sv.container_id,
            "path": caller.path,
            "source_line": locs.get(&sv.symbol_id).and_then(|l| l.1).map(|p| p.1),
            "edge_kinds": edge_kinds,
            "provenance": ["lsp"],
            "contract": sv.contract.surface,
            "hop": 1usize,
            "via": target_id,
            "call_path": [&sv.symbol_id, target_id],
            "call_site": caller.site,
        }));
    }
    Ok(added)
}
