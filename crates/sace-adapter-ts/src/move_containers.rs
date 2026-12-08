//! Bulk TypeScript and JavaScript container moves (`plan_move_containers`).
//!
//! Validates move requests fail-closed and rewrites relative module specifiers across moved
//! containers and their callers using OXC AST + semantic analysis.

mod advisories;

pub(crate) use advisories::may_contain_computed_specifier;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{Argument, Expression, TSModuleReference, TemplateLiteral};
use oxc_parser::Parser;
use oxc_resolver::{ResolveOptions, Resolver, TsconfigDiscovery};
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::{SourceType, Span};
use sace_engine::{
    ContainerMoveRequest, ContainerRename, DynamicStringWarning, FileRewrite, MovePlan,
    SymbolRewrite,
};
use sace_model::{Container, Snapshot, SymbolVersion};

use crate::LANGUAGE;
use crate::extract::line_at;
use crate::project;

const VALUE_EXTS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".d.ts", ".d.mts", ".d.cts",
];

const TYPE_EXTS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".d.ts", ".d.mts", ".d.cts", ".js", ".jsx", ".mjs", ".cjs",
];

const ALL_TS_EXTS: &[&str] = &[
    ".d.mts", ".d.cts", ".d.ts", ".tsx", ".mts", ".cts", ".ts", ".jsx", ".mjs", ".cjs", ".js",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpecifierStyle {
    ExactExt,
    MappedExt(&'static str),
    Extensionless,
    DirectoryIndex { trailing_slash: bool },
}

fn normalize_request_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.contains(['\\', '\0']) {
        return Err(format!("plan_move_containers: invalid path `{raw}`"));
    }
    if raw.starts_with('/') || raw.as_bytes().get(1) == Some(&b':') {
        return Err(format!(
            "plan_move_containers: path `{raw}` must be repo-relative"
        ));
    }
    let trimmed = raw.strip_prefix("./").unwrap_or(raw).trim_end_matches('/');
    if trimmed.is_empty()
        || trimmed
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
        || Path::new(trimmed)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(format!(
            "plan_move_containers: path `{raw}` contains an invalid segment"
        ));
    }
    let probe = format!("{trimmed}/__sace_probe.ts");
    if sace_host::WorkspaceDiscovery::new(Path::new(""))
        .load_in_memory(&probe, "")
        .files
        .is_empty()
    {
        return Err(format!(
            "plan_move_containers: path `{raw}` targets a skipped directory"
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_no_prefix_collisions(
    all_paths: &BTreeSet<&str>,
    renames: &BTreeMap<String, String>,
) -> Result<(), String> {
    let mut final_paths: BTreeSet<String> = all_paths
        .iter()
        .filter(|path| !renames.contains_key(**path))
        .map(|path| (*path).to_string())
        .collect();
    final_paths.extend(renames.values().cloned());
    for path in &final_paths {
        let mut cursor = path.as_str();
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if final_paths.contains(parent) {
                return Err(format!(
                    "plan_move_containers: path `{path}` collides with container `{parent}`"
                ));
            }
            cursor = parent;
        }
    }
    Ok(())
}

fn expand_moves(
    ts_paths: &BTreeSet<&str>,
    all_paths: &BTreeSet<&str>,
    moves: &[ContainerMoveRequest],
) -> Result<BTreeMap<String, String>, String> {
    if moves.is_empty() {
        return Err("plan_move_containers: `moves` is empty".into());
    }
    let mut renames = BTreeMap::new();
    let mut destinations = BTreeSet::new();
    for request in moves {
        let from = normalize_request_path(&request.from_path)?;
        let to = normalize_request_path(&request.to_path)?;
        if from == to {
            return Err(format!(
                "plan_move_containers: source and destination are identical (`{from}`)"
            ));
        }
        let expanded: Vec<(&str, String)> = if let Some(&exact) = ts_paths.get(from.as_str()) {
            vec![(exact, to)]
        } else {
            let prefix = format!("{from}/");
            ts_paths
                .iter()
                .filter_map(|p| {
                    p.strip_prefix(&prefix)
                        .map(|tail| (*p, format!("{to}/{tail}")))
                })
                .collect()
        };
        if expanded.is_empty() {
            return Err(format!(
                "plan_move_containers: no TS/JS container at or under `{from}`"
            ));
        }
        for (old, new) in expanded {
            let old_st = project::source_type(old).ok_or_else(|| {
                format!("plan_move_containers: `{old}` is not a supported TS/JS path")
            })?;
            let new_st = project::source_type(&new).ok_or_else(|| {
                format!("plan_move_containers: `{new}` is not a supported TS/JS path")
            })?;
            if old_st.is_typescript_definition() != new_st.is_typescript_definition() {
                return Err(format!(
                    "plan_move_containers: `{old}` -> `{new}` cannot convert between declaration and implementation files"
                ));
            }
            if all_paths.contains(new.as_str()) {
                return Err(format!(
                    "plan_move_containers: destination `{new}` already exists"
                ));
            }
            if !destinations.insert(new.clone()) {
                return Err(format!(
                    "plan_move_containers: duplicate destination `{new}`"
                ));
            }
            if renames.insert(old.to_string(), new).is_some() {
                return Err(format!(
                    "plan_move_containers: container `{old}` is moved more than once"
                ));
            }
        }
    }
    validate_no_prefix_collisions(all_paths, &renames)?;
    Ok(renames)
}

pub(crate) fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn split_ts_extension(path: &str) -> (&str, &str) {
    ALL_TS_EXTS
        .iter()
        .find_map(|ext| path.strip_suffix(ext).map(|stem| (stem, *ext)))
        .unwrap_or((path, ""))
}

pub(crate) fn join_and_normalize(base_dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = base_dir.split('/').filter(|s| !s.is_empty()).collect();
    for segment in rel.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn relative_specifier(from_dir: &str, to_path: &str, trailing_slash: bool) -> String {
    let from: Vec<&str> = from_dir.split('/').filter(|s| !s.is_empty()).collect();
    let to: Vec<&str> = to_path.split('/').filter(|s| !s.is_empty()).collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let up = from.len().saturating_sub(shared);
    let rest = to.get(shared..).unwrap_or_default();
    let mut out = if up == 0 && rest.is_empty() {
        ".".to_string()
    } else {
        let mut segments = Vec::with_capacity(up + rest.len() + 1);
        if up == 0 {
            segments.push(".");
        } else {
            segments.extend(std::iter::repeat_n("..", up));
        }
        segments.extend(rest.iter().copied());
        segments.join("/")
    };
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

fn extension_aliases(ext: &str, is_type: bool) -> Option<(&'static str, &'static [&'static str])> {
    match ext {
        ".js" if is_type => Some((".js", &[".ts", ".tsx", ".d.ts", ".js"])),
        ".js" => Some((".js", &[".ts", ".tsx", ".js", ".d.ts"])),
        ".jsx" => Some((".jsx", &[".tsx", ".jsx"])),
        ".mjs" if is_type => Some((".mjs", &[".mts", ".d.mts", ".mjs"])),
        ".mjs" => Some((".mjs", &[".mts", ".mjs", ".d.mts"])),
        ".cjs" if is_type => Some((".cjs", &[".cts", ".d.cts", ".cjs"])),
        ".cjs" => Some((".cjs", &[".cts", ".cjs", ".d.cts"])),
        _ => None,
    }
}

pub(crate) fn resolve_relative_target<'a>(
    from_path: &str,
    spec_path: &str,
    ts_paths: &BTreeSet<&'a str>,
    is_type: bool,
) -> Option<(&'a str, SpecifierStyle)> {
    let norm = join_and_normalize(dir_of(from_path), spec_path)?;
    let trailing_slash = spec_path.ends_with('/');
    let exts = if is_type { TYPE_EXTS } else { VALUE_EXTS };
    if !trailing_slash && !norm.is_empty() {
        if let Some(&exact) = ts_paths.get(norm.as_str()) {
            return Some((exact, SpecifierStyle::ExactExt));
        }
        for ext in [".js", ".jsx", ".mjs", ".cjs"] {
            if let Some(stem) = norm.strip_suffix(ext)
                && let Some((orig, aliases)) = extension_aliases(ext, is_type)
            {
                for alias in aliases {
                    if let Some(&found) = ts_paths.get(format!("{stem}{alias}").as_str()) {
                        return Some((found, SpecifierStyle::MappedExt(orig)));
                    }
                }
            }
        }
        for ext in exts {
            if let Some(&found) = ts_paths.get(format!("{norm}{ext}").as_str()) {
                return Some((found, SpecifierStyle::Extensionless));
            }
        }
    }
    let prefix = if norm.is_empty() {
        String::new()
    } else {
        format!("{norm}/")
    };
    for ext in exts {
        if let Some(&found) = ts_paths.get(format!("{prefix}index{ext}").as_str()) {
            return Some((found, SpecifierStyle::DirectoryIndex { trailing_slash }));
        }
    }
    None
}

fn format_specifier(
    new_from: &str,
    new_target: &str,
    style: SpecifierStyle,
    post_move_paths: &BTreeSet<String>,
) -> String {
    let new_from_dir = dir_of(new_from);
    let rel = relative_specifier(new_from_dir, new_target, false);
    match style {
        SpecifierStyle::ExactExt => rel,
        SpecifierStyle::MappedExt(orig) => {
            let (stem, target_ext) = split_ts_extension(&rel);
            let mapped = match target_ext {
                ".mts" | ".d.mts" | ".mjs" => ".mjs",
                ".cts" | ".d.cts" | ".cjs" => ".cjs",
                ".tsx" | ".jsx" if orig == ".jsx" => ".jsx",
                ".jsx" => ".jsx",
                _ => ".js",
            };
            format!("{stem}{mapped}")
        }
        SpecifierStyle::Extensionless => split_ts_extension(&rel).0.to_string(),
        SpecifierStyle::DirectoryIndex { trailing_slash } => {
            let name = new_target.rsplit_once('/').map_or(new_target, |(_, n)| n);
            let target_dir = dir_of(new_target);
            let sibling_collision = !target_dir.is_empty()
                && VALUE_EXTS
                    .iter()
                    .any(|e| post_move_paths.contains(&format!("{target_dir}{e}")));
            if split_ts_extension(name).0 == "index" && !sibling_collision {
                relative_specifier(new_from_dir, target_dir, trailing_slash)
            } else {
                split_ts_extension(&rel).0.to_string()
            }
        }
    }
}

fn format_literal(original_raw: &str, new_value: &str) -> String {
    match original_raw.as_bytes().first().copied().unwrap_or(b'\'') {
        b'"' => format!(
            "\"{}\"",
            new_value.replace('\\', "\\\\").replace('"', "\\\"")
        ),
        b'`' => format!(
            "`{}`",
            new_value
                .replace('\\', "\\\\")
                .replace('`', "\\`")
                .replace("${", "\\${")
        ),
        _ => format!("'{}'", new_value.replace('\\', "\\\\").replace('\'', "\\'")),
    }
}

/// A resolver that follows `tsconfig` `paths`, package `exports` and extension aliases.
pub(crate) fn module_resolver(root: &Path, configured_project: Option<&Path>) -> Resolver {
    let discovery = configured_project.map_or(TsconfigDiscovery::Auto, |cfg| {
        TsconfigDiscovery::Manual(oxc_resolver::TsconfigOptions {
            config_file: root.join(cfg),
            references: oxc_resolver::TsconfigReferences::Auto,
        })
    });
    let options = ResolveOptions {
        tsconfig: Some(discovery),
        extensions: TYPE_EXTS.iter().map(|ext| (*ext).to_owned()).collect(),
        extension_alias: [
            (".js", &[".ts", ".tsx", ".d.ts", ".js"][..]),
            (".jsx", &[".tsx", ".jsx"][..]),
            (".mjs", &[".mts", ".d.mts", ".mjs"][..]),
            (".cjs", &[".cts", ".d.cts", ".cjs"][..]),
        ]
        .into_iter()
        .map(|(ext, aliases)| {
            (
                ext.to_owned(),
                aliases.iter().map(|a| (*a).to_owned()).collect(),
            )
        })
        .collect(),
        condition_names: ["types", "import", "require", "node"]
            .map(str::to_owned)
            .to_vec(),
        main_fields: ["types", "typings", "module", "main"]
            .map(str::to_owned)
            .to_vec(),
        node_path: false,
        ..ResolveOptions::default()
    };
    Resolver::new(options)
}

struct AliasResolver {
    root: PathBuf,
    resolver: Resolver,
    known_paths: BTreeMap<PathBuf, String>,
}

fn build_alias_resolver(
    ts_paths: &BTreeSet<&str>,
    repo_root: Option<&Path>,
    configured_project: Option<&Path>,
) -> Option<AliasResolver> {
    let root = repo_root.and_then(|r| std::path::absolute(r).ok())?;
    let known_paths = ts_paths
        .iter()
        .map(|&p| (root.join(p), p.to_string()))
        .collect();
    Some(AliasResolver {
        resolver: module_resolver(&root, configured_project),
        root,
        known_paths,
    })
}

struct MoveContext<'a> {
    ts_paths: BTreeSet<&'a str>,
    post_move_paths: BTreeSet<String>,
    renames: BTreeMap<String, String>,
    aliases: Option<AliasResolver>,
}

enum SpecifierAction {
    Keep,
    Replace(String),
    Warn(String),
}

fn rewrite_specifier(
    ctx: &MoveContext<'_>,
    old_from: &str,
    new_from: &str,
    spec: &str,
    is_type: bool,
) -> SpecifierAction {
    if !(spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../")) {
        if let Some(aliases) = &ctx.aliases
            && let Ok(resolved) = aliases
                .resolver
                .resolve_file(aliases.root.join(old_from), spec)
            && let Some(rel) = aliases.known_paths.get(resolved.path())
            && let Some((old_t, new_t)) = ctx.renames.get_key_value(rel.as_str())
        {
            return SpecifierAction::Warn(format!(
                "non-relative specifier `{spec}` resolves to moved container `{old_t}` -> `{new_t}`; verify path alias"
            ));
        }
        return SpecifierAction::Keep;
    }
    let (spec_path, suffix) = match spec.find(['?', '#']) {
        Some(i) => (&spec[..i], &spec[i..]),
        None => (spec, ""),
    };
    if let Some((old_target, style)) =
        resolve_relative_target(old_from, spec_path, &ctx.ts_paths, is_type)
    {
        let new_target = ctx
            .renames
            .get(old_target)
            .map_or(old_target, String::as_str);
        if old_from == new_from && old_target == new_target {
            return SpecifierAction::Keep;
        }
        let next = format!(
            "{}{suffix}",
            format_specifier(new_from, new_target, style, &ctx.post_move_paths)
        );
        return if next == spec {
            SpecifierAction::Keep
        } else {
            SpecifierAction::Replace(next)
        };
    }
    let (old_dir, new_dir) = (dir_of(old_from), dir_of(new_from));
    if old_dir == new_dir {
        return SpecifierAction::Keep;
    }
    let Some(norm) = join_and_normalize(old_dir, spec_path) else {
        return SpecifierAction::Warn(format!(
            "relative specifier `{spec}` escapes repository root and cannot be rewritten safely"
        ));
    };
    let next = format!(
        "{}{suffix}",
        relative_specifier(new_dir, &norm, spec_path.ends_with('/'))
    );
    if next == spec {
        SpecifierAction::Keep
    } else {
        SpecifierAction::Replace(next)
    }
}

fn static_template_value(literal: &TemplateLiteral<'_>) -> Option<String> {
    match literal.quasis.as_slice() {
        [only] if literal.expressions.is_empty() => {
            only.value.cooked.as_ref().map(ToString::to_string)
        }
        _ => None,
    }
}

fn is_global_require(semantic: &Semantic<'_>, expr: &Expression<'_>) -> bool {
    let Expression::Identifier(id) = expr.get_inner_expression() else {
        return false;
    };
    id.name == "require"
        && id
            .reference_id
            .get()
            .is_some_and(|r| semantic.scoping().get_reference(r).symbol_id().is_none())
}

struct RewriteSite {
    span: Span,
    specifier: String,
    is_type: bool,
}

struct DynamicSite {
    span: Span,
    reason: &'static str,
}

fn record_node(
    semantic: &Semantic<'_>,
    kind: AstKind<'_>,
    rewrites: &mut Vec<RewriteSite>,
    dynamics: &mut Vec<DynamicSite>,
) {
    match kind {
        AstKind::ImportDeclaration(import) => rewrites.push(RewriteSite {
            span: import.source.span,
            specifier: import.source.value.to_string(),
            is_type: import.import_kind.is_type(),
        }),
        AstKind::ExportFromDeclaration(export) => rewrites.push(RewriteSite {
            span: export.source.span,
            specifier: export.source.value.to_string(),
            is_type: export.export_kind.is_type(),
        }),
        AstKind::ExportAllDeclaration(export) => rewrites.push(RewriteSite {
            span: export.source.span,
            specifier: export.source.value.to_string(),
            is_type: export.export_kind.is_type(),
        }),
        AstKind::TSImportEqualsDeclaration(import) => {
            if let TSModuleReference::ExternalModuleReference(module) = &import.module_reference {
                rewrites.push(RewriteSite {
                    span: module.expression.span,
                    specifier: module.expression.value.to_string(),
                    is_type: import.import_kind.is_type(),
                });
            }
        }
        AstKind::TSImportType(import) => rewrites.push(RewriteSite {
            span: import.source.span,
            specifier: import.source.value.to_string(),
            is_type: true,
        }),
        AstKind::TSExternalModuleDeclaration(module) => rewrites.push(RewriteSite {
            span: module.id.span,
            specifier: module.id.value.to_string(),
            is_type: true,
        }),
        AstKind::ImportExpression(import) => match &import.source {
            Expression::StringLiteral(s) => rewrites.push(RewriteSite {
                span: s.span,
                specifier: s.value.to_string(),
                is_type: false,
            }),
            Expression::TemplateLiteral(t) if static_template_value(t).is_some() => {
                if let Some(specifier) = static_template_value(t) {
                    rewrites.push(RewriteSite {
                        span: t.span,
                        specifier,
                        is_type: false,
                    });
                }
            }
            _ => dynamics.push(DynamicSite {
                span: import.span,
                reason: "dynamic import() specifier cannot be rewritten statically",
            }),
        },
        AstKind::CallExpression(call)
            if is_global_require(semantic, &call.callee)
                || matches!(
                    call.callee.get_inner_expression(),
                    Expression::StaticMemberExpression(m)
                        if m.property.name == "resolve" && is_global_require(semantic, &m.object)
                ) =>
        {
            match call.arguments.first() {
                Some(Argument::StringLiteral(s)) => rewrites.push(RewriteSite {
                    span: s.span,
                    specifier: s.value.to_string(),
                    is_type: false,
                }),
                Some(Argument::TemplateLiteral(t)) if static_template_value(t).is_some() => {
                    if let Some(specifier) = static_template_value(t) {
                        rewrites.push(RewriteSite {
                            span: t.span,
                            specifier,
                            is_type: false,
                        });
                    }
                }
                Some(_) => dynamics.push(DynamicSite {
                    span: call.span,
                    reason: "dynamic require() specifier cannot be rewritten statically",
                }),
                None => {}
            }
        }
        _ => {}
    }
}

fn collect_sites(
    wrapped: &str,
    source_type: SourceType,
) -> Result<(Vec<RewriteSite>, Vec<DynamicSite>), String> {
    let candidates = [
        source_type,
        source_type.with_module(true),
        source_type.with_module(true).with_jsx(true),
    ];
    let mut last_error = None;
    for candidate in candidates {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, wrapped, candidate).parse();
        if parsed.fatal_error {
            last_error = parsed
                .diagnostics
                .errors()
                .next()
                .map(ToString::to_string)
                .or_else(|| Some("fatal parse error".to_string()));
            continue;
        }
        if !parsed.diagnostics.is_empty() && candidate != candidates[2] {
            continue;
        }
        let semantic = SemanticBuilder::new()
            .with_build_nodes(true)
            .build(&parsed.program)
            .semantic;
        let (mut rewrites, mut dynamics) = (Vec::new(), Vec::new());
        for node in semantic.nodes().iter() {
            record_node(&semantic, node.kind(), &mut rewrites, &mut dynamics);
        }
        return Ok((rewrites, dynamics));
    }
    Err(last_error.unwrap_or_else(|| "failed to parse TypeScript/JavaScript source".to_string()))
}

struct BodyContext<'a> {
    old_from: &'a str,
    new_from: &'a str,
    source_type: SourceType,
    base_line: u32,
}

fn rewrite_snippet(
    ctx: &MoveContext<'_>,
    body_ctx: &BodyContext<'_>,
    body: &str,
    prefix: &str,
    suffix: &str,
    warnings: &mut Vec<DynamicStringWarning>,
) -> Result<Option<String>, String> {
    // A global `require` identifier may be written with Unicode escapes.
    if !["import", "from", "require", "module", r"\u"]
        .into_iter()
        .any(|keyword| body.contains(keyword))
    {
        return Ok(None);
    }
    let wrapped = if prefix.is_empty() && suffix.is_empty() {
        std::borrow::Cow::Borrowed(body)
    } else {
        std::borrow::Cow::Owned(format!("{prefix}{body}{suffix}"))
    };
    let (rewrites, dynamics) = collect_sites(&wrapped, body_ctx.source_type)
        .map_err(|err| format!("plan_move_containers: parse `{}`: {err}", body_ctx.old_from))?;
    let (prefix_len, body_end) = (prefix.len(), prefix.len() + body.len());
    let to_local = |span: Span| -> Option<(usize, usize)> {
        let (start, end) = (span.start as usize, span.end as usize);
        (start >= prefix_len && end <= body_end && start <= end)
            .then_some((start - prefix_len, end - prefix_len))
    };
    for site in dynamics {
        if let Some((start, end)) = to_local(site.span) {
            warnings.push(DynamicStringWarning {
                path: body_ctx.new_from.to_string(),
                line: body_ctx
                    .base_line
                    .saturating_add(line_at(body, start).saturating_sub(1)),
                snippet: body.get(start..end).unwrap_or_default().trim().to_string(),
                reason: site.reason.to_string(),
            });
        }
    }
    let mut edits: BTreeMap<(usize, usize), String> = BTreeMap::new();
    for site in rewrites {
        let Some((start, end)) = to_local(site.span) else {
            continue;
        };
        match rewrite_specifier(
            ctx,
            body_ctx.old_from,
            body_ctx.new_from,
            &site.specifier,
            site.is_type,
        ) {
            SpecifierAction::Keep => {}
            SpecifierAction::Replace(next) => {
                edits.insert(
                    (start, end),
                    format_literal(body.get(start..end).unwrap_or_default(), &next),
                );
            }
            SpecifierAction::Warn(reason) => warnings.push(DynamicStringWarning {
                path: body_ctx.new_from.to_string(),
                line: body_ctx
                    .base_line
                    .saturating_add(line_at(body, start).saturating_sub(1)),
                snippet: body.get(start..end).unwrap_or_default().trim().to_string(),
                reason,
            }),
        }
    }
    if edits.is_empty() {
        return Ok(None);
    }
    let mut updated = body.to_string();
    let mut last_start = usize::MAX;
    for ((start, end), replacement) in edits.into_iter().rev() {
        if end > last_start {
            return Err(format!(
                "plan_move_containers: overlapping specifier edits in `{}`",
                body_ctx.old_from
            ));
        }
        updated.replace_range(start..end, &replacement);
        last_start = start;
    }
    Ok((updated != body).then_some(updated))
}

fn symbol_wrapper(snapshot: &Snapshot, symbol: &SymbolVersion) -> (String, &'static str) {
    if symbol.kind == "method" {
        return ("class __Sace {\n".to_string(), "\n}");
    }
    let is_binding = symbol
        .parent_id
        .as_ref()
        .and_then(|parent| snapshot.symbols.get(parent))
        .is_some_and(|parent| parent.kind == "binding_group");
    if is_binding {
        let export = if symbol.visibility == "exported" {
            "export "
        } else {
            ""
        };
        return (format!("{export}{} ", symbol.kind), "");
    }
    (String::new(), "")
}

fn plan_container(
    ctx: &MoveContext<'_>,
    snapshot: &Snapshot,
    container: &Container,
    members: &[&SymbolVersion],
    plan: &mut MovePlan,
) -> Result<(), String> {
    let old_path = container.path_meta.as_str();
    let new_path = ctx.renames.get(old_path).map_or(old_path, String::as_str);
    let source_type = project::source_type(old_path).unwrap_or_else(SourceType::tsx);

    let mut header_changed = false;
    let mut rewritten_header = Vec::with_capacity(container.external_imports.len());
    for (idx, entry) in container.external_imports.iter().enumerate() {
        let body_ctx = BodyContext {
            old_from: old_path,
            new_from: new_path,
            source_type,
            base_line: u32::try_from(idx.saturating_add(1)).unwrap_or(u32::MAX),
        };
        if let Some(updated) = rewrite_snippet(
            ctx,
            &body_ctx,
            entry,
            "",
            "",
            &mut plan.dynamic_string_warnings,
        )? {
            header_changed = true;
            rewritten_header.push(updated);
        } else {
            rewritten_header.push(entry.clone());
        }
    }
    let external_imports = header_changed.then_some(rewritten_header);

    let mut symbol_rewrites = Vec::new();
    for symbol in members {
        if matches!(symbol.kind.as_str(), "trivia" | "binding_group") {
            continue;
        }
        let (prefix, suffix) = symbol_wrapper(snapshot, symbol);
        let body_ctx = BodyContext {
            old_from: old_path,
            new_from: new_path,
            source_type,
            base_line: symbol.source_line.unwrap_or(1),
        };
        if let Some(body) = rewrite_snippet(
            ctx,
            &body_ctx,
            &symbol.body,
            &prefix,
            suffix,
            &mut plan.dynamic_string_warnings,
        )? {
            symbol_rewrites.push(SymbolRewrite {
                symbol_id: symbol.symbol_id.clone(),
                body,
            });
        }
    }

    if let Some(dest) = ctx.renames.get(old_path) {
        plan.container_renames.push(ContainerRename {
            from_path: old_path.to_string(),
            to_path: dest.clone(),
            external_imports,
            symbol_rewrites,
        });
    } else if external_imports.is_some() || !symbol_rewrites.is_empty() {
        plan.file_rewrites.push(FileRewrite {
            path: old_path.to_string(),
            external_imports,
            symbol_rewrites,
        });
    }
    Ok(())
}

/// Plan atomic TypeScript/JavaScript container moves and relative specifier rewrites.
pub(crate) fn plan_move_containers(
    snapshot: &Snapshot,
    moves: &[ContainerMoveRequest],
    repo_root: Option<&Path>,
    configured_project: Option<&Path>,
) -> Result<MovePlan, String> {
    let mut all_paths = BTreeSet::new();
    let mut ts_containers: Vec<&Container> = Vec::new();
    for container in snapshot.containers.values() {
        all_paths.insert(container.path_meta.as_str());
        if container.language == LANGUAGE {
            ts_containers.push(container);
        }
    }
    ts_containers.sort_by(|a, b| a.path_meta.cmp(&b.path_meta));
    let ts_paths: BTreeSet<&str> = ts_containers.iter().map(|c| c.path_meta.as_str()).collect();
    let renames = expand_moves(&ts_paths, &all_paths, moves)?;
    let mut post_move_paths: BTreeSet<String> = ts_paths
        .iter()
        .filter(|p| !renames.contains_key(**p))
        .map(|p| (*p).to_string())
        .collect();
    post_move_paths.extend(renames.values().cloned());
    let ctx = MoveContext {
        aliases: build_alias_resolver(&ts_paths, repo_root, configured_project),
        ts_paths,
        post_move_paths,
        renames,
    };

    let mut by_container: BTreeMap<&str, Vec<&SymbolVersion>> = BTreeMap::new();
    for symbol in snapshot.symbols.values() {
        if symbol.alive && symbol.language == LANGUAGE {
            by_container
                .entry(symbol.container_id.as_str())
                .or_default()
                .push(symbol);
        }
    }
    for members in by_container.values_mut() {
        members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    }

    let mut plan = MovePlan::default();
    for container in ts_containers {
        let members = by_container
            .get(container.container_id.as_str())
            .map_or(&[][..], Vec::as_slice);
        plan_container(&ctx, snapshot, container, members, &mut plan)?;
    }
    plan.container_renames
        .sort_by(|a, b| a.from_path.cmp(&b.from_path));
    plan.file_rewrites.sort_by(|a, b| a.path.cmp(&b.path));
    plan.dynamic_string_warnings.sort_by(|a, b| {
        (&a.path, a.line, &a.snippet, &a.reason).cmp(&(&b.path, b.line, &b.snippet, &b.reason))
    });
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_rejects_empty_moves() {
        assert!(plan_move_containers(&Snapshot::default(), &[], None, None).is_err());
    }

    #[test]
    fn normalizes_and_rejects_invalid_paths() {
        assert_eq!(
            normalize_request_path("src/a/labels.ts").ok().as_deref(),
            Some("src/a/labels.ts")
        );
        assert_eq!(
            normalize_request_path("./src/a/").ok().as_deref(),
            Some("src/a")
        );
        for bad in [
            "",
            "/",
            "/abs/file.ts",
            "C:/win/file.ts",
            "../escape.ts",
            "src/../escape.ts",
            "src/./file.ts",
            "src//file.ts",
            "src\\file.ts",
            "node_modules/pkg/index.ts",
        ] {
            assert!(normalize_request_path(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn relative_paths_and_styles_preserve_conventions() {
        let post: BTreeSet<String> = [
            "src/shared/labels.ts",
            "src/shared/index.ts",
            "src/shared/util.mts",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            format_specifier(
                "src/app/main.ts",
                "src/shared/labels.ts",
                SpecifierStyle::Extensionless,
                &post
            ),
            "../shared/labels"
        );
        assert_eq!(
            format_specifier(
                "src/app/main.ts",
                "src/shared/labels.ts",
                SpecifierStyle::MappedExt(".js"),
                &post
            ),
            "../shared/labels.js"
        );
        assert_eq!(
            format_specifier(
                "src/app/main.ts",
                "src/shared/util.mts",
                SpecifierStyle::MappedExt(".mjs"),
                &post
            ),
            "../shared/util.mjs"
        );
        assert_eq!(
            format_specifier(
                "src/app/main.ts",
                "src/shared/index.ts",
                SpecifierStyle::DirectoryIndex {
                    trailing_slash: false
                },
                &post
            ),
            "../shared"
        );
        assert_eq!(
            format_specifier(
                "src/shared/consumer.ts",
                "src/shared/index.ts",
                SpecifierStyle::DirectoryIndex {
                    trailing_slash: false
                },
                &post
            ),
            "."
        );
    }
}
