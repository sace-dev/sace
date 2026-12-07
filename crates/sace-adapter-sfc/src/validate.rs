use crate::{BlockKind, SfcAdapter, SfcBlock, SfcDialect, scan_blocks};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use sace_adapter_config::ConfigAdapter;
use sace_adapter_css::CssAdapter;
use sace_adapter_html::{Checker as HtmlChecker, Dialect, lexer::Lexed};
use sace_engine::LanguageAdapter;
use sace_engine::overlay::{self, OverlayContainer};
use sace_model::{ContainerId, Diagnostic, Snapshot, SymbolId, SymbolMapEntry};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Checker {
    Vue,
    Svelte,
    Astro,
}

impl Checker {
    fn for_path(path: &str) -> Option<Self> {
        let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "vue" => Some(Self::Vue),
            "svelte" => Some(Self::Svelte),
            "astro" => Some(Self::Astro),
            _ => None,
        }
    }

    fn executable(self) -> &'static str {
        match self {
            Self::Vue => "vue-tsc",
            Self::Svelte => "svelte-check",
            Self::Astro => "astro",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Astro => "astro check",
            _ => self.executable(),
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Vue => &["--noEmit", "--pretty", "false"],
            Self::Svelte => &["--output", "machine", "--workspace", "."],
            Self::Astro => &["check"],
        }
    }

    fn parse(self, line: &str) -> Option<ExternalIssue> {
        let line = strip_ansi(line);
        let (file, line, column, message) = match self {
            Self::Vue => parse_vue(line.trim())?,
            Self::Svelte => parse_svelte(line.trim())?,
            Self::Astro => parse_astro(line.trim())?,
        };
        Some(ExternalIssue {
            file,
            line: line.parse::<usize>().ok().filter(|number| *number > 0)?,
            column: column.parse::<usize>().ok().filter(|number| *number > 0)?,
            message: format!("[{}] {message}", self.label()),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ExternalIssue {
    file: String,
    line: usize,
    column: usize,
    message: String,
}

fn strip_ansi(line: &str) -> String {
    let mut clean = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.next_if_eq(&'[').is_some() {
            for byte in chars.by_ref() {
                if ('@'..='~').contains(&byte) {
                    break;
                }
            }
        } else {
            clean.push(ch);
        }
    }
    clean
}

fn parse_vue(line: &str) -> Option<(String, &str, &str, String)> {
    let (location, message) = line.split_once("): error ")?;
    let (file, position) = location.rsplit_once('(')?;
    let (line, column) = position.split_once(',')?;
    Some((file.to_owned(), line, column, message.to_owned()))
}

fn parse_svelte(line: &str) -> Option<(String, &str, &str, String)> {
    let (timestamp, rest) = line.split_once(' ')?;
    timestamp.parse::<u64>().ok()?;
    let (file, rest) = read_json_string(rest.trim_start().strip_prefix("ERROR ")?.trim_start())?;
    let (position, rest) = rest.trim_start().split_once(' ')?;
    let (line, column) = position.split_once(':')?;
    let (message, _) = read_json_string(rest.trim_start())?;
    Some((file, line, column, message))
}

fn read_json_string(input: &str) -> Option<(String, &str)> {
    let mut strings = serde_json::Deserializer::from_str(input).into_iter::<String>();
    let string = strings.next()?.ok()?;
    Some((string, input.get(strings.byte_offset()..)?))
}

fn parse_astro(line: &str) -> Option<(String, &str, &str, String)> {
    let (location, message) = line.split_once(" - error")?;
    let message = message.strip_prefix([' ', ':'])?.trim_start();
    let (location, column) = location.rsplit_once(':')?;
    let (file, line) = location.rsplit_once(':')?;
    let message = if let Some((code, description)) = message
        .strip_prefix("ts(")
        .and_then(|message| message.split_once("):"))
    {
        format!("TS{code}: {}", description.trim_start())
    } else {
        message.to_owned()
    };
    Some((file.to_owned(), line, column, message))
}

fn source_offset(text: &str, line: usize, column: usize) -> Option<usize> {
    let mut lines = text.split('\n');
    let mut start = 0;
    for _ in 1..line {
        start += lines.next()?.len() + 1;
    }
    let source_line = lines.next()?.trim_end_matches('\r');
    let mut utf16_column = 1;
    for (offset, ch) in source_line.char_indices() {
        if utf16_column + ch.len_utf16() > column {
            return Some(start + offset);
        }
        utf16_column += ch.len_utf16();
    }
    (utf16_column == column).then_some(start + source_line.len())
}

fn diagnostic_at(
    text: &str,
    map: &[SymbolMapEntry],
    offset: usize,
    message: String,
) -> Option<Diagnostic> {
    let entry = map
        .iter()
        .find(|entry| entry.start_byte <= offset && offset < entry.end_byte)
        .or_else(|| {
            (offset == text.len())
                .then(|| map.last())
                .flatten()
                .filter(|entry| entry.end_byte == offset)
        })?;
    let symbol_id = entry.symbol_id.clone()?;
    let prefix = text.as_bytes().get(entry.start_byte..offset)?;
    let line = prefix.split(|&byte| byte == b'\n').count();
    Some(Diagnostic {
        symbol_id,
        line: u32::try_from(line).unwrap_or(u32::MAX),
        message,
        suggestion: None,
    })
}

const AUXILIARY_FILES: &[&str] = &[
    "tsconfig.json",
    "tsconfig.app.json",
    "tsconfig.base.json",
    "tsconfig.node.json",
    "jsconfig.json",
    "package.json",
    "svelte.config.js",
    "svelte.config.ts",
    "svelte.config.mjs",
    "svelte.config.cjs",
    "svelte.config.mts",
    "svelte.config.cts",
    "astro.config.js",
    "astro.config.ts",
    "astro.config.mjs",
    "astro.config.cjs",
    "astro.config.mts",
    "astro.config.cts",
    "vite.config.js",
    "vite.config.ts",
    "vite.config.mjs",
    "vite.config.cjs",
    "vite.config.mts",
    "vite.config.cts",
];

pub(crate) fn auxiliary_files() -> Vec<String> {
    AUXILIARY_FILES.iter().map(ToString::to_string).collect()
}

struct ValidationFile {
    text: String,
    map: Vec<SymbolMapEntry>,
}

fn copy_support_files(source: &Path, target: &Path) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if (name.starts_with('.') && !matches!(name, ".astro" | ".nuxt" | ".svelte-kit"))
            || matches!(name, "dist" | "build" | "target" | "coverage")
        {
            continue;
        }
        let input = entry.path();
        let output = target.join(name);
        let kind = entry.file_type()?;
        if name == "node_modules" && input.is_dir() {
            link_dependencies(&input, &output)?;
        } else if kind.is_dir() {
            fs::create_dir(&output)?;
            copy_support_files(&input, &output)?;
        } else if kind.is_file() && is_support_file(&input) {
            fs::copy(input, output)?;
        }
    }
    Ok(())
}

fn is_support_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(std::ffi::OsStr::to_str),
        Some(
            "ts" | "tsx"
                | "mts"
                | "cts"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "json"
                | "jsonc"
                | "css"
                | "scss"
                | "sass"
                | "less"
                | "html"
                | "svg"
                | "md"
                | "mdx"
        )
    )
}

fn link_dependencies(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with(".vite") || name == ".cache")
        {
            continue;
        }
        let source = entry.path();
        let target = target.join(name);
        sace_host::link_any(&source, &target)?;
    }
    Ok(())
}

fn stage_project(
    root: &Path,
    project: &Path,
    files: &BTreeMap<String, ValidationFile>,
) -> io::Result<()> {
    fs::create_dir(project)?;
    copy_support_files(root, project)?;
    if !project.join("node_modules").exists()
        && let Some(dependencies) = root
            .ancestors()
            .map(|parent| parent.join("node_modules"))
            .find(|path| path.is_dir())
    {
        link_dependencies(&dependencies, &project.join("node_modules"))?;
    }
    for (path, file) in files {
        let relative = Path::new(path);
        if !relative
            .components()
            .all(|component| matches!(component, Component::Normal(name) if name != "node_modules"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid projected SFC path {path}"),
            ));
        }
        let destination = project.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(destination, &file.text)?;
    }
    Ok(())
}

fn find_checker(start: &Path, root: &Path, tool: Checker) -> Option<PathBuf> {
    sace_host::resolve_program(
        tool.executable(),
        Some(sace_host::ProjectBins { start, root }),
    )
}

fn run_checker(
    tool: Checker,
    executable: &Path,
    workdir: &Path,
    scratch: &Path,
) -> io::Result<(ExitStatus, String)> {
    let output = scratch.join("checker-output");
    let stdout = fs::File::create(&output)?;
    let stderr = stdout.try_clone()?;
    let home = sace_host::plain_path(scratch);
    let mut command = sace_host::command(executable);
    command
        .args(tool.args())
        .current_dir(sace_host::plain_path(workdir))
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .env_clear()
        .env("CI", "true")
        .env("NO_COLOR", "1")
        .env("FORCE_COLOR", "0")
        .env("ASTRO_TELEMETRY_DISABLED", "1")
        .env("HOME", &home)
        .env("USERPROFILE", &home);
    for key in ["PATH", "SystemRoot", "WINDIR", "COMSPEC", "PATHEXT"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let timeout =
        sace_host::timeout_from_env("SACE_SFC_EXTERNAL_TIMEOUT_MS", Duration::from_mins(2));
    let exit = sace_host::spawn_bounded(&mut command, timeout)?;
    if exit.timed_out {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "checker timed out"));
    }
    let mut bytes = Vec::new();
    fs::File::open(output)?
        .take(8 * 1024 * 1024)
        .read_to_end(&mut bytes)?;
    Ok((exit.status, String::from_utf8_lossy(&bytes).into_owned()))
}

fn checker_workdir<'a>(
    path: &'a Path,
    root: &Path,
    files: &BTreeMap<String, ValidationFile>,
) -> &'a Path {
    path.ancestors()
        .skip(1)
        .find(|parent| {
            let manifest = parent.join("package.json");
            root.join(&manifest).is_file()
                || sace_engine::adapter::normalize_validation_path(&manifest.to_string_lossy())
                    .is_some_and(|manifest| files.contains_key(&manifest))
        })
        .unwrap_or_else(|| Path::new(""))
}

fn external_diagnostics(
    root: &Path,
    files: &BTreeMap<String, ValidationFile>,
    paths: &BTreeSet<&str>,
    to_check: &BTreeSet<SymbolId>,
) -> io::Result<Vec<Diagnostic>> {
    let root = sace_host::canonical_plain(root)?;
    let checkers: BTreeMap<_, _> = paths
        .iter()
        .filter_map(|path| {
            let checker = Checker::for_path(path)?;
            let workdir = checker_workdir(Path::new(path), &root, files);
            let executable = find_checker(&root.join(workdir), &root, checker)?;
            Some(((checker, workdir), executable))
        })
        .collect();
    if checkers.is_empty() {
        return Ok(Vec::new());
    }
    let scratch = sace_host::ScratchDir::new("sace-sfc")?;
    let project = scratch.path().join("project");
    stage_project(&root, &project, files)?;

    let mut diagnostics = Vec::new();
    let mut stopped = None;
    for ((checker, workdir), executable) in checkers {
        let (status, output) =
            run_checker(checker, &executable, &project.join(workdir), scratch.path())?;
        if stopped_early(checker, status, &output) {
            stopped = Some(checker.label());
        }
        let mut parsed = false;
        for issue in output.lines().filter_map(|line| checker.parse(line)) {
            parsed = true;
            let Some(path) = checker_path(&project, workdir, &issue.file) else {
                continue;
            };
            let Some(file) = files.get(&path) else {
                continue;
            };
            if let Some(diagnostic) = source_offset(&file.text, issue.line, issue.column)
                .and_then(|offset| diagnostic_at(&file.text, &file.map, offset, issue.message))
                .filter(|diagnostic| to_check.contains(&diagnostic.symbol_id))
                && !diagnostics.contains(&diagnostic)
            {
                diagnostics.push(diagnostic);
            }
        }
        if !status.success() && !parsed {
            let summary = output
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("");
            let summary: String = strip_ansi(summary).chars().take(300).collect();
            return Err(io::Error::other(format!(
                "{} exited with {status} without a source diagnostic: {summary}",
                checker.label()
            )));
        }
    }
    if let (Some(label), Some(anchor)) = (stopped, to_check.first()) {
        diagnostics = diagnostics
            .into_iter()
            .map(Diagnostic::incomplete)
            .collect();
        diagnostics.push(Diagnostic::not_run(
            anchor.clone(),
            1,
            format!("{label} stopped before type-checking everything"),
            None,
        ));
    }
    Ok(diagnostics)
}

/// Whether `checker` left code unchecked although it printed findings: it died, or
/// (`vue-tsc` runs `tsc`, which skips type checking after one) it reported a global,
/// configuration or syntax error.
fn stopped_early(checker: Checker, status: ExitStatus, output: &str) -> bool {
    if !status.success() && !matches!(status.code(), Some(1 | 2)) {
        return true;
    }
    checker == Checker::Vue
        && output.lines().any(|line| {
            let line = strip_ansi(line);
            let line = line.trim();
            line.starts_with("error TS")
                || parse_vue(line).is_some_and(|(file, _, _, message)| {
                    Path::new(&file)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                        || is_syntax_code(&message)
                })
        })
}

/// `TS1000`..`TS1999`: the TypeScript parser's codes (and a few checks beside them).
fn is_syntax_code(message: &str) -> bool {
    message
        .strip_prefix("TS1")
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(digits, _)| {
            digits.len() == 3 && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn checker_path(project: &Path, workdir: &Path, path: &str) -> Option<String> {
    let path = sace_host::plain_path(Path::new(path));
    let relative = if path.is_absolute() {
        path.strip_prefix(project).ok()?.to_path_buf()
    } else {
        workdir.join(path)
    };
    sace_engine::adapter::normalize_validation_path(relative.to_str()?)
}

fn mask_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        if *byte != b'\n' && *byte != b'\r' {
            *byte = b' ';
        }
    }
}

fn template_text(source: &str, blocks: &[SfcBlock], dialect: SfcDialect) -> String {
    let mut masked = source.as_bytes().to_vec();
    for block in blocks {
        if block.kind != BlockKind::Template
            || Lexed::static_attr(&block.attributes, "lang").is_some_and(|lang| lang != "html")
        {
            mask_bytes(&mut masked[block.range.clone()]);
        }
    }
    let mut at = 0;
    while at < masked.len() {
        if masked[at..].starts_with(b"<!--") {
            at = masked[at + 4..]
                .windows(3)
                .position(|window| window == b"-->")
                .map_or(masked.len(), |end| at + 7 + end);
            continue;
        }
        if masked[at] == b'{'
            && (dialect != SfcDialect::Vue || masked[at..].starts_with(b"{{"))
            && let Some(end) = crate::blocks::brace_end(&masked, at)
        {
            mask_bytes(&mut masked[at..end]);
            masked[at] = b'x';
            at = end;
        } else {
            at += 1;
        }
    }
    String::from_utf8(masked).unwrap_or_default()
}

fn script_syntax(source: &str, block: &SfcBlock) -> Vec<(usize, String)> {
    if Lexed::static_attr(&block.attributes, "type").is_some_and(|kind| {
        !matches!(
            kind,
            "module"
                | "text/javascript"
                | "application/javascript"
                | "text/ecmascript"
                | "application/ecmascript"
        )
    }) {
        return Vec::new();
    }
    let lang = Lexed::static_attr(&block.attributes, "lang");
    let source_type = match (block.kind, lang) {
        (BlockKind::Frontmatter, _) | (_, Some("ts" | "typescript")) => SourceType::ts(),
        (_, Some("tsx")) => SourceType::tsx(),
        (_, Some("jsx")) => SourceType::jsx(),
        (_, None | Some("js" | "javascript" | "mjs" | "cjs")) => SourceType::mjs(),
        _ => return Vec::new(),
    };
    let allocator = Allocator::default();
    Parser::new(&allocator, &source[block.content.clone()], source_type)
        .parse()
        .diagnostics
        .into_iter()
        .map(|diagnostic| {
            let offset = diagnostic
                .labels
                .first()
                .and_then(|label| usize::try_from(label.offset()).ok())
                .unwrap_or(0);
            let offset = (block.content.start + offset).min(block.range.end.saturating_sub(1));
            (offset, diagnostic.to_string())
        })
        .collect()
}

fn style_syntax(source: &str, block: &SfcBlock) -> Vec<(usize, String)> {
    let lang = Lexed::static_attr(&block.attributes, "lang").unwrap_or("css");
    if !matches!(lang, "css" | "scss" | "sass" | "less") {
        return Vec::new();
    }
    let path = format!("component.{lang}");
    let text = &source[block.content.clone()];
    let css = CssAdapter::new();
    let snapshot = css.import_texts(&[(path.clone(), text.to_owned())]);
    let Some(container_id) = snapshot.containers.keys().next() else {
        return Vec::new();
    };
    let Ok(projected) = css.project_container(&snapshot, container_id) else {
        return Vec::new();
    };
    let Some(map) = projected.maps.get(&path) else {
        return Vec::new();
    };
    let ids = snapshot.symbols.keys().cloned().collect();
    css.validate_scoped(&snapshot, &ids)
        .err()
        .into_iter()
        .flatten()
        .filter_map(|diagnostic| {
            let part = map
                .iter()
                .find(|entry| entry.symbol_id.as_ref() == Some(&diagnostic.symbol_id))?;
            let body = text.get(part.start_byte..part.end_byte)?;
            let line = usize::try_from(diagnostic.line).ok()?;
            let offset = source_offset(body, line, 1).unwrap_or(body.len());
            Some((
                block.content.start + part.start_byte + offset,
                diagnostic.message,
            ))
        })
        .collect()
}

fn fast_syntax(path: &str, source: &str) -> Vec<(usize, String)> {
    let Some(dialect) = SfcDialect::from_path(path) else {
        return Vec::new();
    };
    let blocks = match scan_blocks(path, source) {
        Ok(blocks) => blocks,
        Err(error) => {
            let line = error
                .strip_prefix("line ")
                .and_then(|error| error.split_once(':'))
                .and_then(|(line, _)| line.parse::<usize>().ok())
                .unwrap_or(1);
            let start = source_offset(source, line, 1).unwrap_or(source.len());
            let rest = &source[start..];
            let indent = rest.len() - rest.trim_start_matches([' ', '\t']).len();
            return vec![(start + indent, error)];
        }
    };
    let markup = template_text(source, &blocks, dialect);
    let mut diagnostics: Vec<_> = HtmlChecker::check(&markup, Dialect::Html)
        .into_iter()
        .filter(|issue| !issue.message.starts_with("duplicate id="))
        .map(|issue| (issue.offset, issue.message))
        .collect();
    for block in &blocks {
        match block.kind {
            BlockKind::Script
            | BlockKind::ScriptSetup
            | BlockKind::ScriptModule
            | BlockKind::Frontmatter => diagnostics.extend(script_syntax(source, block)),
            BlockKind::Style => diagnostics.extend(style_syntax(source, block)),
            _ => {}
        }
    }
    diagnostics
}

fn project_file(
    adapter: &SfcAdapter,
    snapshot: &Snapshot,
    id: &ContainerId,
    path: &str,
    language: &str,
) -> Result<ValidationFile, String> {
    let mut projected = match language {
        "config" => ConfigAdapter::new().project_container(snapshot, id)?,
        _ => adapter.project_container(snapshot, id)?,
    };
    Ok(ValidationFile {
        text: projected
            .files
            .remove(path)
            .ok_or_else(|| format!("SFC validator could not project file {path}"))?,
        map: projected.maps.remove(path).unwrap_or_default(),
    })
}

fn auxiliary_source(entry: &OverlayContainer<'_>) -> ValidationFile {
    let mut text = String::new();
    for header in &entry.container.external_imports {
        text.push_str(header);
        if !header.ends_with('\n') {
            text.push('\n');
        }
    }
    let mut members = entry.symbols.clone();
    members.sort_by_key(|symbol| (symbol.order_rank, &symbol.symbol_id));
    let mut map = Vec::with_capacity(members.len());
    for symbol in members {
        let start_byte = text.len();
        text.push_str(&symbol.body);
        map.push(SymbolMapEntry {
            start_byte,
            end_byte: text.len(),
            symbol_id: Some(symbol.symbol_id.clone()),
            line_offset: 1,
        });
    }
    ValidationFile { text, map }
}

pub(crate) fn scoped(
    adapter: &SfcAdapter,
    repo_root: Option<&Path>,
    snapshot: &Snapshot,
    to_check: &BTreeSet<SymbolId>,
) -> Result<(), Vec<Diagnostic>> {
    let Some(anchor) = to_check.first() else {
        return Ok(());
    };
    // Every use reports a check that could not be carried out, never a finding about the code.
    let report = |symbol_id: &SymbolId, message: String| {
        Diagnostic::not_run(symbol_id.clone(), 1, message, None)
    };
    let checked: BTreeMap<_, _> = to_check
        .iter()
        .filter_map(|id| Some((&snapshot.symbols.get(id)?.container_id, id)))
        .collect();
    let mut files = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut paths = BTreeSet::new();
    let mut config_changed = false;
    for (id, symbol) in checked {
        let Some(container) = snapshot.containers.get(id) else {
            continue;
        };
        let path = container.path_meta.as_str();
        if !adapter.serves_path(path) {
            config_changed |= is_auxiliary(path);
            continue;
        }
        let file = project_file(adapter, snapshot, id, path, &container.language)
            .map_err(|message| vec![report(symbol, message)])?;
        for (offset, message) in fast_syntax(path, &file.text) {
            if let Some(diagnostic) = diagnostic_at(&file.text, &file.map, offset, message)
                && to_check.contains(&diagnostic.symbol_id)
            {
                diagnostics.push(diagnostic);
            }
        }
        paths.insert(path);
        files.insert(path.to_owned(), file);
    }
    // A block that does not parse leaves the type check unrun.
    if !diagnostics.is_empty() {
        return Err(diagnostics
            .into_iter()
            .map(Diagnostic::incomplete)
            .collect());
    }
    let Some(root) = repo_root.filter(|_| external_enabled()) else {
        return Ok(());
    };
    let overlay = overlay::collect(
        snapshot,
        |container| is_auxiliary(&container.path_meta),
        |container| adapter.serves_path(&container.path_meta),
    );
    let mut entries = overlay.configs;
    entries.extend(overlay.sources);
    // Header-only files were projected by the previous loop even without live symbols.
    entries.extend(overlay.deleted_sources);
    entries.sort_by_key(|entry| entry.id);
    for entry in &entries {
        let container = entry.container;
        let path = container.path_meta.as_str();
        let serves_path = adapter.serves_path(path);
        if serves_path && config_changed {
            paths.insert(path);
        }
        if files.contains_key(path) {
            continue;
        }
        let file = if serves_path || container.language == "config" {
            project_file(adapter, snapshot, entry.id, path, &container.language)
                .map_err(|message| vec![report(anchor, message)])?
        } else {
            auxiliary_source(entry)
        };
        files.insert(path.to_owned(), file);
    }
    if paths.is_empty() {
        return Ok(());
    }
    let diagnostics = external_diagnostics(root, &files, &paths, to_check)
        .map_err(|error| vec![report(anchor, format!("SFC checker failed: {error}"))])?;
    if diagnostics.is_empty() {
        Ok(())
    } else {
        Err(diagnostics)
    }
}

fn is_auxiliary(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|name| AUXILIARY_FILES.contains(&name))
}

fn external_enabled() -> bool {
    !std::env::var("SACE_SFC_EXTERNAL_CHECK")
        .is_ok_and(|value| matches!(value.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
}

#[cfg(test)]
mod tests;
