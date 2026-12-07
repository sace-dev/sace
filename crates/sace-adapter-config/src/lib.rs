//! # `sace-adapter-config` — built-in pure-Rust structured config & operational data adapter
//!
//! Supported files: JSON / JSONC (`.json`, `.jsonc`, `tsconfig*.json`), TOML (`.toml`), YAML
//! (`.yaml`, `.yml`), `Dockerfile` / `*.dockerfile`, `Makefile` / `GNUmakefile`, shell
//! (`.sh`, `.bash`), `.env.example`, `.gitignore` and `.editorconfig`. Every file is partitioned
//! LOSSLESSLY into contiguous symbols, validated strictly (fail-closed) and projected byte for
//! byte. Zero third-party parser dependencies.
//!
//! Each config file is validated as a whole whenever one of its symbols is written, so
//! concurrent edits of different symbols (`[dependencies]` vs `[dev-dependencies]`, two
//! `package.json` keys, two CI jobs) never conflict, while any edit that breaks the file's
//! syntax, duplicates a key or changes the symbol structure is rejected with the symbol id and
//! the 1-based line inside that symbol's body.
//!
//! GitHub Actions workflows (top-level `on:` + `jobs:`) also reject unknown, self and cyclic job
//! `needs`. Their job symbols are the only ones with dependency edges: `References` to every job
//! they `need`, and `Calls` to the `scripts` symbol of each `package.json` whose scripts their
//! `run:` steps invoke (`npm run x`, `npm test`, `pnpm x`, `yarn x`; `working-directory`, `cd`
//! and `--prefix` honoured), so `callers` on a job or a `scripts` symbol finds the CI jobs.
//!
//! Creating symbols: a body must hold exactly one symbol (leading comment lines included) and
//! should end with a line break. Repeated names get a `#<n>` display suffix (`[[bin]]#2`): pass
//! that `display_name` explicitly when creating another repeated array-of-tables entry or an
//! unnamed Dockerfile stage (`stage<N>`).

pub use format::Format;
use part::{DEFAULT_NAMESPACE, Issue, base_name, line_of, slug};
use sace_engine::bridges::{self, Role};
use sace_engine::{
    CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis, SyntaxError,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub mod format;
pub mod infra;
pub mod json;
pub mod part;
pub mod toml;
pub mod yaml;

/// Adapter language identifier for `sace-adapter-config`.
pub const LANGUAGE: &str = "config";

/// Directories never descended into by [`ConfigAdapter::import_repo`].
pub const SKIP_DIRS: [&str; 16] = [
    ".git",
    "target",
    "node_modules",
    "vendor",
    ".lake",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".next",
    ".turbo",
    "coverage",
    ".idea",
];

/// The structured config & operational data [`LanguageAdapter`] (see the crate docs).
#[derive(Debug, Clone, Copy, Default)]
pub struct ConfigAdapter;

impl ConfigAdapter {
    /// Files larger than this are not imported.
    pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

    pub fn new() -> Self {
        Self
    }

    /// Container + member symbols of file `rel` (format `format`) with id slug `path_slug`.
    pub fn build_file(
        rel: &str,
        text: &str,
        format: Format,
        path_slug: &str,
    ) -> (Container, Vec<SymbolVersion>) {
        let cid = format!("ctr_cfg_{path_slug}");
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let mut syms = Vec::new();
        for (i, p) in format.parts(text).into_iter().enumerate() {
            let tail = if p.namespace == DEFAULT_NAMESPACE {
                slug(&p.name)
            } else {
                format!("{}_{}", slug(&p.namespace), slug(&p.name))
            };
            let base = format!("sym_cfg_{path_slug}__{tail}");
            let mut sid = base.clone();
            let mut k = 2;
            while !taken.insert(sid.clone()) {
                sid = format!("{base}_{k}");
                k += 1;
            }
            let body = text[p.start..p.end].to_string();
            let contract = Self::contract(format, &p.path, p.value, &body);
            let mut sv = SymbolVersion {
                symbol_id: sid,
                alive: true,
                language: LANGUAGE.into(),
                kind: p.kind.into(),
                display_name: p.name.clone(),
                namespace: p.namespace.clone(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                doc: format.doc(&body),
                body,
                contract,
                refs: BTreeSet::new(),
                order_rank: u64::try_from(i + 1)
                    .unwrap_or(u64::MAX)
                    .saturating_mul(1024),
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            sv.rehash();
            syms.push(sv);
        }
        let mut ctr = Container::new(cid, LANGUAGE, format.name(), rel, true);
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        (ctr, syms)
    }

    /// `<format> <key path>: <value kind>`, e.g. `toml dependencies: table`, plus one
    /// `provides env:<NAME>` line per environment variable the symbol defines (see
    /// [`env_provides`]).
    fn contract(format: Format, path: &str, value: &str, body: &str) -> Contract {
        let mut surface = format!("{} {path}: {value}", format.name());
        for key in env_provides(format, path, body) {
            surface.push('\n');
            surface.push_str(&bridges::fact_line(Role::Provides, &key));
        }
        Contract::new(LANGUAGE, surface)
    }

    /// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for config files under
    /// `root`: Git's view of the work tree (tracked and untracked files minus every exclude rule)
    /// inside one, else a plain walk; [`SKIP_DIRS`], symlinks and nested repositories skipped,
    /// files over [`Self::MAX_FILE_BYTES`] left out.
    fn discovery(root: &Path) -> sace_host::WorkspaceDiscovery<'static> {
        sace_host::WorkspaceDiscovery::new(root)
            .select(|path| Format::for_path(path).is_some())
            .skip_dirs(&SKIP_DIRS)
            .root_gitignore(false)
            .max_file_bytes(Self::MAX_FILE_BYTES)
    }

    /// Every config file under `root` (repo-relative, `/`-separated, sorted) [`Self::discovery`]
    /// lists.
    pub fn discover(root: &Path) -> Result<Vec<String>, String> {
        Self::discovery(root)
            .discover()
            .map(|listing| listing.paths)
    }

    /// Import the files [`Self::discovery`] loaded (a non-UTF-8 file cannot round-trip through a
    /// `String` body, so it stays out).
    fn import_loaded(loaded: &sace_host::Loaded) -> Result<Snapshot, String> {
        loaded.report("sace-adapter-config");
        let mut snap = Snapshot::default();
        let extracted = sace_host::parallel_map(&loaded.files, |(rel, text)| {
            let format = Format::for_path(rel)?;
            let path_slug = sace_model::sha256_hex(rel.as_bytes());
            Some(Self::build_file(rel, text, format, &path_slug))
        })?;
        for (ctr, syms) in extracted.into_iter().flatten() {
            for sv in syms {
                snap.symbols.insert(sv.symbol_id.clone(), sv);
            }
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        Self::link_workflows(&mut snap);
        snap.compute_id();
        Ok(snap)
    }

    /// Live members of container `cid` in projection order `(order_rank, symbol_id)`, with
    /// `extra` (a symbol being analysed) taking its own slot.
    fn members<'a>(
        snap: &'a Snapshot,
        cid: &str,
        extra: Option<&'a SymbolVersion>,
    ) -> Vec<&'a SymbolVersion> {
        if !snap.containers.contains_key(cid) {
            return extra.into_iter().collect();
        }
        let mut seen = BTreeSet::new();
        let mut out = snap.live_symbols_in_container(cid);
        out.retain(|symbol| {
            seen.insert(symbol.symbol_id.as_str())
                && extra.is_none_or(|extra| extra.symbol_id != symbol.symbol_id)
        });
        if let Some(e) = extra.filter(|e| e.alive) {
            out.push(e);
        }
        out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        out
    }

    fn format_of<'s>(snap: &'s Snapshot, cid: &str) -> Option<(&'s str, Format)> {
        let path = snap.containers.get(cid)?.path_meta.as_str();
        Format::for_path(path).map(|f| (path, f))
    }

    fn diag(
        symbol_id: &str,
        line: u32,
        message: String,
        suggestion: impl Into<String>,
    ) -> Diagnostic {
        Diagnostic {
            symbol_id: symbol_id.to_string(),
            line: line.max(1),
            message,
            suggestion: Some(suggestion.into()),
        }
    }

    /// Validate one container: structure (re-import fixed point) + full-file format check.
    fn validate_container(
        snap: &Snapshot,
        cid: &str,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        let mems = Self::members(snap, cid, None);
        let Some((path, format)) = Self::format_of(snap, cid) else {
            let path = snap
                .containers
                .get(cid)
                .map_or(cid, |c| c.path_meta.as_str());
            return mems
                .first()
                .map(|sv| {
                    vec![Self::diag(
                        &sv.symbol_id,
                        1,
                        format!("`{path}` is not a file type the config adapter supports"),
                        "move the symbols to a .json / .jsonc / .toml container",
                    )]
                })
                .unwrap_or_default();
        };
        if mems.is_empty() {
            return Vec::new();
        }
        let raw: Vec<&str> = mems.iter().map(|sv| sv.body.as_str()).collect();
        let bodies = format.project(&raw);
        let mut starts = Vec::with_capacity(bodies.len());
        let mut text = String::new();
        for b in &bodies {
            starts.push(text.len());
            text.push_str(b);
        }
        let locate =
            |offset: usize| -> usize { starts.partition_point(|s| *s <= offset).saturating_sub(1) };
        let mut out = Vec::new();
        let issues = format.check(&text);
        for issue in &issues {
            let mut idx = locate(issue.offset);
            let mut offset = issue.offset;
            if let Some(rel) = issue.related {
                let ridx = locate(rel);
                if !to_check.contains(&mems[idx].symbol_id)
                    && to_check.contains(&mems[ridx].symbol_id)
                {
                    idx = ridx;
                    offset = rel;
                }
            }
            out.push(Self::issue_diag(
                path,
                &text,
                &mems,
                &bodies,
                starts[idx],
                idx,
                offset,
                issue,
            ));
        }
        let whole_document = mems.len() == 1 && mems[0].kind == "document";
        if issues.is_empty()
            && !whole_document
            && let Some(d) =
                Self::structure_diag(path, format, &text, &mems, &bodies, &starts, to_check)
        {
            out.push(d);
        }
        out
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one call site; the values are all needed for one message"
    )]
    fn issue_diag(
        path: &str,
        text: &str,
        mems: &[&SymbolVersion],
        bodies: &[String],
        start: usize,
        idx: usize,
        offset: usize,
        issue: &Issue,
    ) -> Diagnostic {
        let body_line = line_of(&bodies[idx], offset.saturating_sub(start));
        let file_line = line_of(text, offset);
        Self::diag(
            &mems[idx].symbol_id,
            body_line,
            format!(
                "`{path}` line {file_line} (`{}` line {body_line}): {}",
                mems[idx].display_name, issue.message
            ),
            issue.suggestion.clone(),
        )
    }

    /// The projection must re-import to exactly the current members (names + bytes).
    fn structure_diag(
        path: &str,
        format: Format,
        text: &str,
        mems: &[&SymbolVersion],
        bodies: &[String],
        starts: &[usize],
        to_check: &BTreeSet<SymbolId>,
    ) -> Option<Diagnostic> {
        let parts = format.parts(text);
        let same = |i: usize| {
            parts.get(i).is_some_and(|p| {
                base_name(&p.name) == base_name(&mems[i].display_name)
                    && text[p.start..p.end] == *bodies[i]
            })
        };
        let bad = (0..mems.len())
            .find(|i| !same(*i))
            .or((parts.len() != mems.len()).then_some(mems.len() - 1))?;
        let blame = if to_check.contains(&mems[bad].symbol_id) || bad == 0 {
            bad
        } else if to_check.contains(&mems[bad - 1].symbol_id) {
            bad - 1
        } else {
            bad
        };
        let sv = mems[blame];
        let found = parts.get(blame);
        let (line, what) = match found {
            Some(p) if p.start == starts[blame] && p.end < starts[blame] + bodies[blame].len() => {
                let line = line_of(&bodies[blame], p.end - starts[blame]);
                (line, format!("its body holds another symbol starting on line {line}"))
            }
            Some(p) if p.start == starts[blame] && base_name(&p.name) != base_name(&sv.display_name) => {
                (1, format!("it now declares `{}` instead of `{}`", p.name, sv.display_name))
            }
            _ => (1, "symbol boundaries would move (a body must hold exactly one symbol and end with a line break)".to_string()),
        };
        Some(Self::diag(
            &sv.symbol_id,
            line,
            format!(
                "`{path}` no longer re-imports to the same symbols at `{}`: {what}",
                sv.display_name
            ),
            "put each new key / table / section in its own symbol (create_symbol), keep the declared name (or use rename_symbol), and end every body with a line break",
        ))
    }

    /// Contract + doc (+ workflow job edges) of `symbol` as a re-import of its projected
    /// container would extract them.
    fn analyze(overlay: &Snapshot, symbol: &SymbolVersion) -> SymbolAnalysis {
        let Some((_, format)) = Self::format_of(overlay, &symbol.container_id) else {
            return SymbolAnalysis {
                refs: BTreeSet::new(),
                contract: Contract::new(LANGUAGE, format!("{}: text", symbol.display_name)),
                doc: Some(String::new()),
            };
        };
        let mems = Self::members(overlay, &symbol.container_id, Some(symbol));
        let raw: Vec<&str> = mems.iter().map(|sv| sv.body.as_str()).collect();
        let bodies = format.project(&raw);
        let text: String = bodies.concat();
        let pos = mems.iter().position(|sv| sv.symbol_id == symbol.symbol_id);
        let parts = format.partition(&text).filter(|p| p.len() == mems.len());
        let contract = match (pos, parts) {
            (Some(i), Some(parts)) => {
                Self::contract(format, &parts[i].path, parts[i].value, &symbol.body)
            }
            _ => Self::contract(format, &symbol.display_name, "text", ""),
        };
        let refs = if format == Format::Yaml {
            Self::workflow_refs(overlay, &mems, &text)
                .remove(&symbol.symbol_id)
                .unwrap_or_default()
        } else {
            BTreeSet::new()
        };
        SymbolAnalysis {
            refs,
            contract,
            doc: Some(format.doc(&symbol.body)),
        }
    }

    /// `(kind, display name, top-level?)` of a lone symbol body, inferred without knowing the
    /// file format (`parse_symbol` only sees the body).
    fn infer(body: &str) -> Result<(&'static str, String, bool), (u32, String)> {
        let mut line_no = 0u32;
        let mut first = None;
        let mut comment = None;
        for line in body.lines() {
            line_no += 1;
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if t.starts_with(['#', ';']) || t.starts_with("//") || t.starts_with("/*") {
                if comment.is_none() && !t.starts_with("#!") {
                    comment = Some(
                        t.trim_start_matches(['#', '/', '*', ';'])
                            .trim()
                            .to_string(),
                    );
                }
                continue;
            }
            first = Some((line, t));
            break;
        }
        let Some((raw, t)) = first else {
            return match comment {
                Some(c) if !c.is_empty() => Ok(("section", c, true)),
                _ => Err((
                    1,
                    "body holds no key, table, section or block (only blank lines)".into(),
                )),
            };
        };
        let top = !raw.starts_with([' ', '\t']);
        if t == "---" || t.starts_with("--- ") {
            return Ok(("separator", "---".into(), true));
        }
        if t == "-" || t.starts_with("- ") {
            return Ok(("document", "(document)".into(), true));
        }
        if t.get(..5).is_some_and(|w| w.eq_ignore_ascii_case("FROM ")) && t.len() > 5 {
            let args: Vec<&str> = t
                .split_whitespace()
                .skip(1)
                .filter(|a| !a.starts_with("--"))
                .collect();
            let name = match args.as_slice() {
                [_, kw, name] if kw.eq_ignore_ascii_case("as") => (*name).to_string(),
                _ => "stage".to_string(),
            };
            return Ok(("stage", name, true));
        }
        if let Some(name) = infra::Infra::function_name(raw) {
            return Ok(("function", name, true));
        }
        if t.starts_with('[') {
            if let Ok((statements, _)) = toml::parse(t)
                && let Some(st) = statements.iter().find(|s| s.kind != "comment")
            {
                return Ok((st.kind, st.display.clone(), true));
            }
            return Ok(("section", t.trim_end().to_string(), true));
        }
        if t.starts_with('{') {
            return Ok(("preamble", "(preamble)".into(), true));
        }
        if t.starts_with('}') {
            return Ok(("epilogue", "(epilogue)".into(), true));
        }
        if t.starts_with(['"', '\'']) {
            let quote = t.as_bytes()[0];
            let bytes = t.as_bytes();
            let mut i = 1;
            while i < bytes.len() && bytes[i] != quote {
                i += if quote == b'"' && bytes[i] == b'\\' {
                    2
                } else {
                    1
                };
            }
            let decoded = match t.get(..=i) {
                Some(lit) if quote == b'"' => serde_json::from_str::<String>(lit).ok(),
                Some(lit) if lit.len() >= 2 => Some(lit[1..lit.len() - 1].replace("''", "'")),
                _ => None,
            };
            return decoded
                .map(|key| ("key", key, true))
                .ok_or((line_no, "unterminated quoted key".into()));
        }
        if let Ok((statements, _)) = toml::parse(&format!("{t}\n"))
            && let Some(st) = statements.iter().find(|s| s.kind == "key")
        {
            return Ok(("key", st.display.clone(), true));
        }
        // YAML `key: value` / Makefile `target: prerequisites` (a TAB recipe follows).
        let bytes = t.as_bytes();
        let colon = (0..bytes.len())
            .find(|&k| bytes[k] == b':' && matches!(bytes.get(k + 1), None | Some(b' ' | b'\t')));
        if let Some(k) = colon.filter(|k| !t[..*k].contains('=') && !t[..*k].trim().is_empty()) {
            let skip = usize::try_from(line_no).unwrap_or(usize::MAX);
            let recipe = body.lines().skip(skip).any(|l| l.starts_with('\t'));
            return Ok((
                if recipe { "target" } else { "key" },
                t[..k].trim().to_string(),
                top,
            ));
        }
        let assignment = t.strip_prefix("export ").map_or(t, str::trim_start);
        if let Some((key, _)) = assignment.split_once('=')
            && !key.trim().is_empty()
        {
            return Ok(("key", key.trim().to_string(), true));
        }
        Ok((
            "section",
            comment
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| t.to_string()),
            top,
        ))
    }
}

/// GitHub Actions dependency edges: `jobs.<id>` -> `jobs.<needed>` (`References`) and
/// `jobs.<id>` -> the `scripts` symbol of every `package.json` whose scripts its `run:` steps
/// invoke (`Calls`), so `callers` traces CI jobs across YAML and `package.json`.
impl ConfigAdapter {
    /// Directory (`""` = root) -> (`scripts` symbol, script names) of every `package.json`.
    fn package_scripts(snap: &Snapshot) -> BTreeMap<String, (SymbolId, BTreeSet<String>)> {
        let mut out = BTreeMap::new();
        for (cid, ctr) in &snap.containers {
            let dir = match ctr.path_meta.rsplit_once('/') {
                Some((dir, "package.json")) => dir,
                None if ctr.path_meta == "package.json" => "",
                _ => continue,
            };
            let mems = Self::members(snap, cid, None);
            let Some(scripts) = mems
                .iter()
                .find(|sv| sv.display_name == "scripts" && sv.namespace == DEFAULT_NAMESPACE)
            else {
                continue;
            };
            let raw: Vec<&str> = mems.iter().map(|sv| sv.body.as_str()).collect();
            let text = Format::Json.project(&raw).concat();
            let names = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| {
                    v.get("scripts")?
                        .as_object()
                        .map(|o| o.keys().cloned().collect())
                })
                .unwrap_or_default();
            out.insert(dir.to_string(), (scripts.symbol_id.clone(), names));
        }
        out
    }

    /// `scripts` symbols defining the script `call` runs: the nearest `package.json` at or above
    /// its directory; when there is none, when the call runs at the root without the root
    /// defining it, or when the directory is unknown: every `package.json` defining it.
    fn script_targets<'p>(
        pkgs: &'p BTreeMap<String, (SymbolId, BTreeSet<String>)>,
        call: &infra::ScriptCall,
    ) -> Vec<&'p SymbolId> {
        let defines = |(id, names): &'p (SymbolId, BTreeSet<String>)| {
            names.contains(&call.script).then_some(id)
        };
        if let Some(mut dir) = call.dir.as_deref() {
            loop {
                if let Some(pkg) = pkgs.get(dir) {
                    if let Some(id) = defines(pkg) {
                        return vec![id];
                    }
                    if !dir.is_empty() {
                        return Vec::new();
                    }
                    break;
                }
                if dir.is_empty() {
                    break;
                }
                dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
            }
        }
        pkgs.values().filter_map(defines).collect()
    }

    /// Edges of every job of the workflow whose members are `mems` and projected text `text`
    /// (empty unless it is a GitHub Actions workflow).
    fn workflow_refs(
        snap: &Snapshot,
        mems: &[&SymbolVersion],
        text: &str,
    ) -> BTreeMap<SymbolId, BTreeSet<DependencyEdge>> {
        let mut out = BTreeMap::new();
        let workflows = yaml::workflows(text);
        if workflows.is_empty() {
            return out;
        }
        // Job symbols by position (the stored namespace of a created symbol may differ).
        let Some(parts) = yaml::partition(text).filter(|p| p.len() == mems.len()) else {
            return out;
        };
        let pkgs = Self::package_scripts(snap);
        for wf in workflows {
            let ids: BTreeMap<&str, &SymbolId> = parts
                .iter()
                .zip(mems)
                .filter(|(p, _)| p.namespace == wf.namespace)
                .map(|(p, sv)| (base_name(&p.name), &sv.symbol_id))
                .collect();
            for job in &wf.jobs {
                let Some(&sid) = ids.get(job.id.as_str()) else {
                    continue;
                };
                let mut refs = BTreeSet::new();
                for (need, _) in &job.needs {
                    if let Some(&to) = ids.get(need.as_str()).filter(|to| **to != sid) {
                        refs.insert(DependencyEdge {
                            to: to.clone(),
                            kind: EdgeKind::References,
                        });
                    }
                }
                for run in &job.runs {
                    for call in infra::script_calls(&run.script, &run.dir) {
                        for to in Self::script_targets(&pkgs, &call) {
                            refs.insert(DependencyEdge {
                                to: to.clone(),
                                kind: EdgeKind::Calls,
                            });
                        }
                    }
                }
                out.insert(sid.clone(), refs);
            }
        }
        out
    }

    /// Set the `refs` of every workflow job of `snap` (once every file is imported).
    fn link_workflows(snap: &mut Snapshot) {
        let batches = {
            let yaml_containers: Vec<&ContainerId> = snap
                .containers
                .iter()
                .filter(|(_, ctr)| Format::for_path(&ctr.path_meta) == Some(Format::Yaml))
                .map(|(cid, _)| cid)
                .collect();
            let scan = |cid: &&ContainerId| {
                let mems = Self::members(snap, cid, None);
                let text: String = mems.iter().map(|sv| sv.body.as_str()).collect();
                Self::workflow_refs(snap, &mems, &text)
            };
            sace_host::parallel_map(&yaml_containers, scan)
                .unwrap_or_else(|_| yaml_containers.iter().map(scan).collect())
        };
        let mut found = BTreeMap::new();
        for batch in batches {
            found.extend(batch);
        }
        for (sid, refs) in found {
            if let Some(sv) = snap.symbols.get_mut(&sid) {
                sv.refs = refs;
                sv.rehash();
            }
        }
    }
}

impl LanguageAdapter for ConfigAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    /// Every write re-validates its WHOLE file; the only edges (workflow job `needs` and `run:`
    /// -> `package.json` scripts) are re-extracted whenever the job is written.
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

    /// Live symbols with a resolved edge to `target`: workflow jobs that `need` it or whose
    /// `run:` steps call scripts of its `package.json`.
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

    /// A workflow job whose `run:` steps may call package scripts needs every `package.json`
    /// `scripts` symbol in its analysis slice, even one no edge leads to yet.
    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        let runs_scripts = symbol.language == LANGUAGE
            && symbol.body.contains("run")
            && ["npm", "pnpm", "yarn"]
                .iter()
                .any(|tool| symbol.body.contains(tool));
        if runs_scripts {
            vec!["\"scripts\":".to_string()]
        } else {
            Vec::new()
        }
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
                sv.language == LANGUAGE
                    && overlay_snapshot.containers.contains_key(&sv.container_id)
            })
            .map(|sv| &sv.container_id)
            .collect();
        let diags: Vec<Diagnostic> = containers
            .into_iter()
            .flat_map(|cid| Self::validate_container(overlay_snapshot, cid, to_check))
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
        let mems = Self::members(snapshot, container_id, None);
        let raw: Vec<&str> = mems.iter().map(|sv| sv.body.as_str()).collect();
        let bodies = match Format::for_path(&ctr.path_meta) {
            Some(format) => format.project(&raw),
            None => raw.iter().map(ToString::to_string).collect(),
        };
        let mut text = String::new();
        let mut map = Vec::with_capacity(bodies.len());
        for (sv, body) in mems.iter().zip(&bodies) {
            let start = text.len();
            text.push_str(body);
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

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        match Self::infer(body) {
            Ok((kind, display, top_level)) => Ok(ParsedSymbol {
                ok: true,
                kind: Some(kind.into()),
                namespace: top_level.then(|| DEFAULT_NAMESPACE.into()),
                display_name: Some(display),
                visibility: Some("public".into()),
                contract: None,
                doc: None,
                syntax_error: None,
            }),
            Err((line, message)) => Ok(ParsedSymbol {
                ok: false,
                syntax_error: Some(SyntaxError { line, message }),
                ..ParsedSymbol::default()
            }),
        }
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let loaded = Self::discovery(Path::new(repo_root)).load_repo()?;
        Self::import_loaded(&loaded)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let loaded = Self::discovery(Path::new(repo_root)).load_files(rel_paths)?;
        Self::import_loaded(&loaded)
    }

    /// [`Self::import_files`] of a root holding only `content` at `path`, without touching disk:
    /// the import reads nothing beyond the loaded file.
    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        let loaded = Self::discovery(Path::new("")).load_in_memory(path, content);
        Ok(Self::import_loaded(&loaded)?)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_engine::visibility_is_one_of(&symbol.visibility, &["public"])
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        Format::for_path(path).map(|_| LANGUAGE.to_string())
    }
}

#[cfg(test)]
mod tests;

/// The `env:<NAME>` boundary keys a config symbol defines (`sace_engine::bridges`): the variable
/// of a `.env.example` / `.env.sample` / `.env.template` line, the `ENV` keys of a Dockerfile
/// stage, and the `env:` / `environment:` keys of a YAML symbol (docker-compose services, GitHub
/// Actions workflows, jobs and steps). Sorted, de-duplicated, invalid names dropped.
pub fn env_provides(format: Format, path: &str, body: &str) -> Vec<String> {
    let names: BTreeSet<String> = match format {
        Format::Infra(infra::Infra::Dotenv) => std::iter::once(path.to_string()).collect(),
        Format::Infra(infra::Infra::Dockerfile) => dockerfile_env_names(body),
        Format::Yaml => yaml_env_names(body),
        _ => BTreeSet::new(),
    };
    names
        .into_iter()
        .filter_map(|n| bridges::normalize_key(&format!("env:{n}")))
        .collect()
}

/// Keys of every `ENV k=v ...` / `ENV k v` instruction of a Dockerfile body.
fn dockerfile_env_names(body: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in body.lines() {
        let t = line.trim_start();
        let Some(rest) = t
            .get(..4)
            .filter(|w| w.eq_ignore_ascii_case("env "))
            .map(|_| &t[4..])
        else {
            continue;
        };
        let rest = rest.trim();
        if rest.contains('=') {
            for word in rest.split_whitespace() {
                if let Some((k, _)) = word.split_once('=') {
                    out.insert(k.to_string());
                }
            }
        } else if let Some(k) = rest.split_whitespace().next() {
            out.insert(k.to_string());
        }
    }
    out
}

/// Keys of every `env:` / `environment:` mapping or list in a YAML body: block maps
/// (`KEY: value`), block lists (`- KEY=value`, `- KEY`) and flow forms (`{KEY: v}`, `[KEY=v]`).
/// Indentation-based and linear; never fails.
fn yaml_env_names(body: &str) -> BTreeSet<String> {
    fn indent(line: &str) -> usize {
        line.len() - line.trim_start_matches(' ').len()
    }
    fn unquote(s: &str) -> &str {
        s.trim().trim_matches(|c| c == '"' || c == '\'')
    }
    fn item_key(item: &str) -> &str {
        let item = unquote(item);
        unquote(item.split_once(['=', ':']).map_or(item, |(k, _)| k))
    }
    let lines: Vec<&str> = body.lines().collect();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let mut t = line.trim_start_matches(' ');
        let mut base = indent(line);
        if let Some(rest) = t.strip_prefix("- ") {
            base += 2 + (rest.len() - rest.trim_start_matches(' ').len());
            t = rest.trim_start_matches(' ');
        }
        let Some(rest) = t
            .strip_prefix("env:")
            .or_else(|| t.strip_prefix("environment:"))
        else {
            continue;
        };
        let rest = rest.split(" #").next().unwrap_or_default().trim();
        if let Some(flow) = rest.strip_prefix('{').or_else(|| rest.strip_prefix('[')) {
            let flow = flow.trim_end_matches(['}', ']']);
            out.extend(
                flow.split(',')
                    .map(item_key)
                    .filter(|k| !k.is_empty())
                    .map(ToString::to_string),
            );
            continue;
        }
        if !rest.is_empty() {
            continue;
        }
        let mut child = None;
        while let Some(next) = lines.get(i) {
            let n = next.trim_start_matches(' ');
            if n.is_empty() || n.starts_with('#') {
                i += 1;
                continue;
            }
            let ind = indent(next);
            if ind <= base || child.is_some_and(|c| ind < c) {
                break;
            }
            i += 1;
            if *child.get_or_insert(ind) != ind {
                continue;
            }
            let key = n.strip_prefix("- ").map_or_else(
                || n.split_once(':').map_or("", |(k, _)| unquote(k)),
                item_key,
            );
            if !key.is_empty() {
                out.insert(key.to_string());
            }
        }
    }
    out
}
