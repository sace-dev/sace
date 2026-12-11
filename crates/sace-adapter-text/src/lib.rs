//! # `sace-adapter-text` — built-in pure-Rust generic text / passthrough adapter
//!
//! Opt-in (`--adapter text=builtin` or `text=builtin:<pattern>,...`) home for plain-text files
//! no dedicated adapter owns: notes, templates, Nix / NSIS scripts, INI-style configs, CSV data.
//! Each selected file becomes ONE container holding ONE whole-file `document` symbol whose body
//! holds the source text, including any BOM, CRLF and missing final newline. Exports encode
//! the text using the project's source encoding policy.
//!
//! - Selection: [`DEFAULT_PATTERNS`], or the comma / whitespace separated patterns of
//!   `SACE_TEXT_EXTENSIONS` (replaces the defaults; a leading `+` appends to them). A pattern is
//!   a `.ext` suffix (case-insensitive), an exact file name (`flow.txt`) or a glob
//!   (`templates/*.txt`, `**/ci/*.pipeline`, `*.tmpl`); see [`Pattern`]. `sace-sgp` and
//!   `sace-server` register the adapter as the polyglot router's FALLBACK
//!   (`RouterAdapter::register_fallback`): a file a configured specific adapter (`rust`,
//!   `config`, the Markdown overlay, ...) owns stays with that adapter even when a pattern
//!   also selects it.
//! - Safety: files over [`TextAdapter::MAX_FILE_BYTES`] (8 MiB), files with no applicable
//!   text encoding, and binary files (any NUL byte) are skipped on import.
//! - Validation (fail closed): a text container must sit at a selected path and hold at most one
//!   live symbol; its body must be non-empty, NUL-free and within the size cap. Otherwise the
//!   file would not re-import to the same symbol.
//! - Contract: the constant `text: document` (text has no public face, so body edits never
//!   impact other symbols); `doc`: the first non-blank line (≤ [`DOC_MAX_CHARS`] chars).

pub use pattern::{Pattern, glob_match};
use sace_engine::{
    CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis, SyntaxError,
};
use sace_host::{SOURCE_ENCODINGS_PATH, SourceEncoding, SourceEncodings};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub mod pattern;

/// Adapter language identifier for `sace-adapter-text`.
pub const LANGUAGE: &str = "text";

const LATIN1_CONTAINER_KIND: &str = "latin-1-text";

/// Environment variable holding custom patterns (see the crate docs).
pub const PATTERNS_ENV: &str = "SACE_TEXT_EXTENSIONS";

/// The `--adapter text=<program>` that selects this in-process adapter (see
/// [`TextAdapter::from_builtin_command`]).
pub const BUILTIN: &str = "builtin";

/// Built-in command for the default fallback route.
pub const CATCH_ALL_BUILTIN: &str = "builtin:**";

/// Patterns selected when no custom ones are configured.
pub const DEFAULT_PATTERNS: [&str; 14] = [
    ".txt",
    ".text",
    ".tmpl",
    ".gotmpl",
    ".tpl",
    ".nix",
    ".nsi",
    ".nsh",
    ".ini",
    ".cfg",
    ".conf",
    ".csv",
    ".tsv",
    ".properties",
];

/// Kind of the single whole-file symbol of a text container.
pub const DOCUMENT_KIND: &str = "document";

/// Display name of the whole-file symbol (path independent, so `create_symbol` and a re-import
/// agree on it).
pub const DOCUMENT_NAME: &str = "(document)";

/// Namespace of the whole-file symbol.
pub const NAMESPACE: &str = "text";

/// Maximum length (in chars) of the `doc` extracted from a body's first non-blank line.
pub const DOC_MAX_CHARS: usize = 120;

/// Why a file's bytes cannot be a text symbol body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// Larger than the adapter's byte cap.
    TooLarge,
    /// Holds a NUL byte at this offset (binary content).
    Binary(usize),
    /// Not valid UTF-8 (valid up to this offset).
    NotUtf8(usize),
}

/// The generic text / passthrough [`LanguageAdapter`] (see the crate docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextAdapter {
    patterns: Vec<Pattern>,
    max_file_bytes: u64,
}

impl Default for TextAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl TextAdapter {
    /// Default byte cap: files larger than this are not imported (matches `sace-adapter-config`).
    pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

    /// Adapter selecting [`DEFAULT_PATTERNS`].
    pub fn new() -> Self {
        Self {
            patterns: DEFAULT_PATTERNS
                .iter()
                .filter_map(|p| Pattern::parse(p).ok())
                .collect(),
            max_file_bytes: Self::MAX_FILE_BYTES,
        }
    }

    /// Adapter selecting exactly `specs` (each parsed with [`Pattern::parse`]; duplicates
    /// dropped). Fails on an invalid spec or an empty list.
    pub fn with_patterns<I, S>(specs: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut patterns = Vec::new();
        for spec in specs {
            let p = Pattern::parse(spec.as_ref())?;
            if !patterns.contains(&p) {
                patterns.push(p);
            }
        }
        if patterns.is_empty() {
            return Err("no text patterns given".into());
        }
        Ok(Self {
            patterns,
            max_file_bytes: Self::MAX_FILE_BYTES,
        })
    }

    /// Adapter from a `SACE_TEXT_EXTENSIONS`-style spec: comma / whitespace separated patterns
    /// replacing the defaults, or appended to them when the spec starts with `+`. A blank spec
    /// keeps the defaults.
    pub fn from_spec(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let (append, list) = raw
            .strip_prefix('+')
            .map_or((false, raw), |rest| (true, rest));
        let specs: Vec<&str> = list
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .collect();
        if specs.is_empty() {
            return Ok(Self::new());
        }
        if append {
            Self::with_patterns(DEFAULT_PATTERNS.iter().copied().chain(specs))
        } else {
            Self::with_patterns(specs)
        }
    }

    /// Adapter configured from `SACE_TEXT_EXTENSIONS` ([`Self::from_spec`]); defaults when unset.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var(PATTERNS_ENV) {
            Ok(raw) => Self::from_spec(&raw).map_err(|e| format!("{PATTERNS_ENV}=`{raw}`: {e}")),
            Err(std::env::VarError::NotPresent) => Ok(Self::new()),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err(format!("{PATTERNS_ENV} is not valid UTF-8"))
            }
        }
    }

    /// The built-in adapter an `--adapter text=<program>[,<arg>...]` route selects, or `None` when
    /// the route is a sidecar command (shared by `sace-sgp` and `sace-server`):
    /// - `builtin` (no args): [`Self::from_env`] (`SACE_TEXT_EXTENSIONS`, else the defaults);
    /// - `builtin:<pattern>[,<pattern>...]` (the CLI splits on `,`, so the first pattern rides in
    ///   `program`): [`Self::from_spec`] of exactly that list (`+` first appends to the defaults).
    ///
    /// `Some(Err)` for arguments after a bare `builtin`, an empty list or an invalid pattern.
    pub fn from_builtin_command(program: &str, args: &[String]) -> Option<Result<Self, String>> {
        if program == BUILTIN {
            return Some(if args.is_empty() {
                Self::from_env()
            } else {
                Err(format!(
                    "`{BUILTIN}` takes no arguments; list patterns as `{BUILTIN}:.ext1,.ext2`"
                ))
            });
        }
        let first = program.strip_prefix(BUILTIN)?.strip_prefix(':')?;
        let spec = std::iter::once(first)
            .chain(args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(",");
        Some(if spec.trim_matches([',', '+', ' ']).is_empty() {
            Err(format!(
                "`{BUILTIN}:` needs at least one pattern (e.g. `{BUILTIN}:.lean,.qnt,flake.nix`)"
            ))
        } else {
            Self::from_spec(&spec).map_err(|e| format!("`{program}`: {e}"))
        })
    }

    /// Same adapter with another byte cap (`0` rejects every non-empty file).
    pub fn with_max_file_bytes(mut self, max: u64) -> Self {
        self.max_file_bytes = max;
        self
    }

    /// The active byte cap.
    pub fn max_file_bytes(&self) -> u64 {
        self.max_file_bytes
    }

    /// The active patterns, in configuration order.
    pub fn patterns(&self) -> &[Pattern] {
        &self.patterns
    }

    /// Whether repo-relative `rel` is the root source encoding policy or matches configured
    /// text paths.
    pub fn matches(&self, rel: &str) -> bool {
        let rel = rel.replace('\\', "/");
        let rel = rel.trim_start_matches("./");
        for component in rel.split('/') {
            if matches!(component, "" | "." | "..") || component.contains('\0') {
                return false;
            }
        }
        !Path::new(rel).is_absolute()
            && (rel == SOURCE_ENCODINGS_PATH || self.patterns.iter().any(|p| p.matches(rel)))
    }

    /// Check `bytes` against the byte cap, binary (NUL) content and UTF-8.
    pub fn check_bytes(&self, bytes: &[u8]) -> Result<(), Rejection> {
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > self.max_file_bytes {
            return Err(Rejection::TooLarge);
        }
        if let Some(at) = bytes.iter().position(|b| *b == 0) {
            return Err(Rejection::Binary(at));
        }
        std::str::from_utf8(bytes)
            .map(|_| ())
            .map_err(|e| Rejection::NotUtf8(e.valid_up_to()))
    }

    /// `bytes` as a text body, or why it cannot be one.
    pub fn decode(&self, bytes: Vec<u8>) -> Result<String, Rejection> {
        self.check_bytes(&bytes)?;
        String::from_utf8(bytes).map_err(|e| Rejection::NotUtf8(e.utf8_error().valid_up_to()))
    }

    /// `sym_txt_` / `ctr_txt_` id slug of a path: lowercase ASCII alphanumerics, `_` elsewhere.
    pub fn slug(s: &str) -> String {
        let mut out = String::new();
        for c in s.chars() {
            if c.is_ascii_alphanumeric() {
                out.push(c.to_ascii_lowercase());
            } else if !out.ends_with('_') {
                out.push('_');
            }
        }
        let t = out.trim_matches('_');
        if t.is_empty() { "x".into() } else { t.into() }
    }

    /// The constant contract of every text symbol.
    pub fn contract() -> Contract {
        Contract::new(LANGUAGE, "text: document")
    }

    /// First non-blank line of `body`, trimmed, at most [`DOC_MAX_CHARS`] chars.
    pub fn doc_of(body: &str) -> String {
        body.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| l.trim_start_matches('\u{feff}').trim())
            .map(|l| l.chars().take(DOC_MAX_CHARS).collect())
            .unwrap_or_default()
    }

    /// Container + (zero or one) member symbol of file `rel` holding `text`, with id slug
    /// `path_slug`. An empty file yields an empty container.
    pub fn build_file(rel: &str, text: &str, path_slug: &str) -> (Container, Vec<SymbolVersion>) {
        let cid = format!("ctr_txt_{path_slug}");
        let mut syms = Vec::new();
        if !text.is_empty() {
            let mut sv = SymbolVersion {
                symbol_id: format!("sym_txt_{path_slug}"),
                alive: true,
                language: LANGUAGE.into(),
                kind: DOCUMENT_KIND.into(),
                display_name: DOCUMENT_NAME.into(),
                namespace: NAMESPACE.into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                doc: Self::doc_of(text),
                body: text.to_string(),
                contract: Self::contract(),
                refs: BTreeSet::new(),
                order_rank: 1024,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: Some(1),
            };
            sv.rehash();
            syms.push(sv);
        }
        let mut ctr = Container::new(cid, LANGUAGE, LANGUAGE, rel, true);
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        (ctr, syms)
    }

    /// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for the selected files
    /// under `root`: Git's view of the work tree (tracked and unignored files) inside one, else a
    /// plain walk; symlinks and nested repositories skipped, files over the byte
    /// cap left out.
    fn discovery<'a>(&'a self, root: &Path) -> sace_host::WorkspaceDiscovery<'a> {
        sace_host::WorkspaceDiscovery::new(root)
            .select(|rel| self.matches(rel))
            .max_file_bytes(self.max_file_bytes)
    }

    /// Every selected file under `root` (repo-relative, `/`-separated, sorted), skipping
    /// symlinks, nested repositories and untracked Git-ignored files.
    pub fn discover(&self, root: &Path) -> Result<Vec<String>, String> {
        self.discovery(root).discover().map(|listing| listing.paths)
    }

    /// Import decoded source text from workspace discovery.
    fn import_loaded(loaded: &sace_host::Loaded) -> Result<Snapshot, String> {
        loaded.report("sace-adapter-text");
        let extracted = sace_host::parallel_map(&loaded.files, |(rel, text)| {
            let path_slug = sace_model::sha256_hex(rel.as_bytes());
            let (mut container, symbols) = Self::build_file(rel, text, &path_slug);
            if loaded.source_encodings.for_path(rel) == SourceEncoding::Latin1 {
                container.kind = LATIN1_CONTAINER_KIND.into();
                container.rehash();
            }
            (container, symbols)
        })?;
        let mut snap = Snapshot::default();
        for (container, symbols) in extracted {
            for symbol in symbols {
                snap.symbols.insert(symbol.symbol_id.clone(), symbol);
            }
            snap.containers
                .insert(container.container_id.clone(), container);
        }
        snap.compute_id();
        Ok(snap)
    }

    /// Live members of container `cid` in projection order `(order_rank, symbol_id)`.
    fn members<'a>(snap: &'a Snapshot, cid: &str) -> Vec<&'a SymbolVersion> {
        let mut seen = BTreeSet::new();
        let mut out = snap.live_symbols_in_container(cid);
        out.retain(|symbol| seen.insert(symbol.symbol_id.as_str()));
        out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        out
    }

    fn line_of(body: &str, offset: usize) -> u32 {
        let before = body.as_bytes().get(..offset).unwrap_or(body.as_bytes());
        // `n` newlines split the prefix into `n + 1` pieces: the 1-based line of `offset`.
        let line = before.split(|b| *b == b'\n').count();
        u32::try_from(line).unwrap_or(u32::MAX)
    }

    fn diag(symbol_id: &str, line: u32, message: String, suggestion: &str) -> Diagnostic {
        Diagnostic {
            symbol_id: symbol_id.to_string(),
            line: line.max(1),
            message,
            suggestion: Some(suggestion.to_string()),
        }
    }

    /// Body-level problems of one symbol (`None` when it is a valid whole-file body).
    fn body_issue(
        &self,
        body: &str,
        encoding: SourceEncoding,
    ) -> Option<(u32, String, &'static str)> {
        if body.is_empty() {
            return Some((
                1,
                "empty body: an empty text file re-imports with no symbol".into(),
                "delete_symbol to empty the file, or write some content",
            ));
        }
        if let Some(at) = body.as_bytes().iter().position(|byte| *byte == 0) {
            return Some((
                Self::line_of(body, at),
                "binary content: body holds a NUL byte (binary files are not imported)".into(),
                "remove the NUL byte; keep binary files out of text containers",
            ));
        }
        let bytes = match encoding.encoded_len(body) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Some((
                    Self::line_of(body, error.offset),
                    error.to_string(),
                    "use characters representable in the file's declared encoding",
                ));
            }
        };
        if u64::try_from(bytes).unwrap_or(u64::MAX) > self.max_file_bytes {
            return Some((
                1,
                format!(
                    "body encodes to {bytes} bytes, over the text adapter's {}-byte cap (the file would not re-import)",
                    self.max_file_bytes
                ),
                "split the content across several files",
            ));
        }
        None
    }

    /// Validate one text container: selected path, at most one live symbol, valid body.
    fn validate_container(
        &self,
        snap: &Snapshot,
        cid: &str,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        let mems = Self::members(snap, cid);
        let (path, encoding) =
            snap.containers
                .get(cid)
                .map_or((cid, SourceEncoding::Utf8), |container| {
                    let encoding = if container.kind == LATIN1_CONTAINER_KIND {
                        SourceEncoding::Latin1
                    } else {
                        SourceEncoding::Utf8
                    };
                    (container.path_meta.as_str(), encoding)
                });
        let mut out = Vec::new();
        if !self.matches(path) {
            let patterns: Vec<String> = self.patterns.iter().map(ToString::to_string).collect();
            for sv in mems.iter().filter(|sv| to_check.contains(&sv.symbol_id)) {
                out.push(Self::diag(
                    &sv.symbol_id,
                    1,
                    format!(
                        "`{path}` is not a file the text adapter imports (patterns: {})",
                        patterns.join(", ")
                    ),
                    "move the container to a matching path or add a pattern to SACE_TEXT_EXTENSIONS",
                ));
            }
        }
        if let Some((first, extra)) = mems.split_first() {
            for sv in extra {
                out.push(Self::diag(
                    &sv.symbol_id,
                    1,
                    format!(
                        "`{path}` already holds whole-file symbol `{}`: a text file is exactly one symbol, so `{}` would merge into it on re-import",
                        first.symbol_id, sv.symbol_id
                    ),
                    "edit the existing document symbol (write_symbol / replace_in_symbol) instead of creating another",
                ));
            }
        }
        for sv in mems.iter().filter(|sv| to_check.contains(&sv.symbol_id)) {
            if let Some((line, message, suggestion)) = self.body_issue(&sv.body, encoding) {
                out.push(Self::diag(
                    &sv.symbol_id,
                    line,
                    format!("`{path}`: {message}"),
                    suggestion,
                ));
            } else if path == SOURCE_ENCODINGS_PATH
                && let Err(error) = SourceEncodings::from_bytes(sv.body.as_bytes())
            {
                out.push(Self::diag(
                    &sv.symbol_id,
                    1,
                    error,
                    "declare one exact source path per latin-1 rule",
                ));
            }
        }
        out
    }

    fn analyze(symbol: &SymbolVersion) -> SymbolAnalysis {
        SymbolAnalysis {
            refs: BTreeSet::new(),
            contract: Self::contract(),
            doc: Some(Self::doc_of(&symbol.body)),
        }
    }
}

impl LanguageAdapter for TextAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    /// Every write re-validates its whole file; text symbols have no edges.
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

    fn impacted_in_language(
        &self,
        snapshot: &Snapshot,
        language: &str,
        targets: &BTreeSet<SymbolId>,
    ) -> Option<BTreeSet<SymbolId>> {
        Some(sace_engine::reverse_dependents(
            snapshot, language, targets, false,
        ))
    }

    /// Live symbols with a resolved edge to `target` (text symbols themselves have none).
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| {
                sv.refs
                    .iter()
                    .any(|e| &e.to == target && e.kind != EdgeKind::Unresolved)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let containers: BTreeSet<&ContainerId> = to_check
            .iter()
            .filter_map(|sid| overlay_snapshot.symbols.get(sid))
            .filter(|sv| {
                sv.alive
                    && sv.language == LANGUAGE
                    && overlay_snapshot.containers.contains_key(&sv.container_id)
            })
            .map(|sv| &sv.container_id)
            .collect();
        let diags: Vec<Diagnostic> = containers
            .into_iter()
            .flat_map(|cid| self.validate_container(overlay_snapshot, cid, to_check))
            .collect();
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }

    /// The live member bodies concatenated verbatim (one member for a valid container).
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mems = Self::members(snapshot, container_id);
        let mut text = String::new();
        let mut map = Vec::with_capacity(mems.len());
        for sv in mems {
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
        _overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let a = Self::analyze(symbol);
        Ok((a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        _overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        Ok(Self::analyze(symbol))
    }

    /// Any non-empty, NUL-free body within the byte cap is one whole-file `document`.
    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        if let Some((line, message, _)) = self.body_issue(body, SourceEncoding::Utf8) {
            return Ok(ParsedSymbol {
                ok: false,
                syntax_error: Some(SyntaxError { line, message }),
                ..ParsedSymbol::default()
            });
        }
        Ok(ParsedSymbol {
            ok: true,
            kind: Some(DOCUMENT_KIND.into()),
            namespace: Some(NAMESPACE.into()),
            display_name: Some(DOCUMENT_NAME.into()),
            visibility: Some("public".into()),
            contract: Some(Self::contract()),
            doc: Some(Self::doc_of(body)),
            syntax_error: None,
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let loaded = self.discovery(Path::new(repo_root)).load_repo()?;
        Self::import_loaded(&loaded)
    }

    fn import_links_are_file_local(&self) -> bool {
        true
    }

    fn supports_sparse_indexed_import(&self) -> bool {
        true
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let loaded = self.discovery(Path::new(repo_root)).load_files(rel_paths)?;
        Self::import_loaded(&loaded)
    }

    /// [`Self::import_files`] of a root holding only `content` at `path`, without touching disk:
    /// the import reads nothing beyond the loaded file.
    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        let loaded = self.discovery(Path::new("")).load_in_memory(path, content);
        Ok(Self::import_loaded(&loaded)?)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_engine::visibility_is_one_of(&symbol.visibility, &["public"])
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        self.matches(path).then(|| LANGUAGE.to_string())
    }
    /// Plain text holds no path-dependent content: a move relocates the file verbatim (same symbol
    /// id, same bytes) and rewrites nothing. The destination must be a selected text path, or the
    /// moved file would not re-import as the same document.
    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[sace_engine::ContainerMoveRequest],
    ) -> Result<sace_engine::MovePlan, String> {
        sace_engine::plan_verbatim_moves(snapshot.containers.values(), moves, &|container, dest| {
            if container.language != LANGUAGE {
                return Err(format!(
                    "cannot move non-text container `{}` (language `{}`) with the text adapter",
                    container.path_meta, container.language
                ));
            }
            if !self.matches(dest) {
                return Err(format!(
                    "text move destination `{dest}` is not a selected text path, so it would not re-import as the same document"
                ));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod move_tests;
