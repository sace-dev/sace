//! # `sace-adapter-md` — built-in pure-Rust Markdown (`.md`) & Cursor rules (`.mdc`) adapter
//!
//! Every Markdown file is partitioned LOSSLESSLY into contiguous symbols whose concatenation in
//! `(order_rank, symbol_id)` order is exactly the original bytes:
//!
//! - `frontmatter`: the leading `---` ... `---` YAML block (plus trailing blank lines). Cursor
//!   rule fields (`description`, `globs`, `alwaysApply`) land in `doc` and `contract.surface`.
//! - `preamble`: any bytes before the first ATX heading.
//! - `section`: one ATX heading (outside fenced code) plus everything up to the next heading.
//!   `namespace` is `path > Parent > ...`, `contract.surface` is `h<level> #<github-anchor>` (so
//!   a heading rename changes the face and re-checks every doc linking to the old anchor).
//!
//! Edges (`EdgeKind::References`): explicit links to other docs / sections / local anchors / code
//! files, and soft backtick mentions of a UNIQUE live code symbol (`CommitEngine`,
//! `Type::method`). Broken explicit links are validated with a configurable ratchet
//! ([`LinkRatchet`]); the `baseline-delta` default stores the accepted pre-existing broken links
//! of each section as `md-broken-link:<target>` `Unresolved` edges and only ever shrinks them.
//!
//! Wrap code adapters with [`MarkdownOverlay`] so Markdown sees the FULL polyglot snapshot (a
//! plain `RouterAdapter` child only sees its own language, so doc → code edges cannot resolve).

mod discover;
mod frontmatter;
mod indexed;
mod links;
mod model;
mod move_containers;
mod overlay;
mod parse;
mod rename;
mod slug;

pub use discover::discover;
pub use model::{BROKEN_LINK_PREFIX, LANGUAGE, OFF_SNAPSHOT_LINK_PREFIX, is_markdown_path};
pub use overlay::MarkdownOverlay;
pub use slug::github_slug;

use model::{BrokenLink, Ctx, baseline_keys, members, refs_with_baseline};
use parse::PartKind;
use sace_engine::{
    CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SplicePolicy, SymbolAnalysis,
    SyntaxError,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Environment variable selecting the link ratchet ([`MarkdownAdapter::from_env`]).
pub const RATCHET_ENV: &str = "SACE_MD_LINK_RATCHET";

/// How broken explicit links block a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkRatchet {
    /// Default automatic downward ratchet: a broken link that is not in the section's stored
    /// baseline (`md-broken-link:` edges, seeded at import) rejects; fixing a legacy broken link
    /// drops it from the baseline for good.
    #[default]
    BaselineDelta,
    /// Boy Scout rule: every broken link inside a checked (edited or impacted) symbol rejects;
    /// untouched sections are ignored.
    TouchedSection,
    /// Every broken link anywhere in a checked container rejects.
    Strict,
}

impl LinkRatchet {
    /// Parse `baseline-delta` / `touched-section` / `strict`.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "baseline-delta" | "baseline" | "delta" | "" => Some(Self::BaselineDelta),
            "touched-section" | "touched" => Some(Self::TouchedSection),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BaselineDelta => "baseline-delta",
            Self::TouchedSection => "touched-section",
            Self::Strict => "strict",
        }
    }
}

/// The Markdown / Cursor rules [`LanguageAdapter`] (see the crate docs).
#[derive(Debug, Clone, Default)]
pub struct MarkdownAdapter {
    ratchet: LinkRatchet,
    repo_root: Option<PathBuf>,
}

/// Which files exist besides the snapshot's own while relinking.
#[derive(Clone, Copy)]
enum Disk<'a> {
    /// The files under this root (none without one).
    Root(Option<&'a Path>),
    /// None at all: an in-memory import (see [`Ctx::for_in_memory_import`]).
    Empty,
}

impl MarkdownAdapter {
    /// `baseline-delta` ratchet, no repo root (links to non-Markdown files outside the snapshot
    /// cannot be verified and are accepted).
    pub fn new() -> Self {
        Self::default()
    }

    /// Ratchet from `$SACE_MD_LINK_RATCHET` (default `baseline-delta`) and repo root from
    /// `$SACE_REPO_ROOT` (when set).
    pub fn from_env() -> Result<Self, String> {
        let mut out = Self::new();
        if let Ok(raw) = std::env::var(RATCHET_ENV) {
            out.ratchet = LinkRatchet::parse(&raw).ok_or_else(|| {
                format!("{RATCHET_ENV}=`{raw}`: expected baseline-delta, touched-section or strict")
            })?;
        }
        if let Ok(root) = std::env::var("SACE_REPO_ROOT")
            && !root.trim().is_empty()
        {
            out.repo_root = Some(PathBuf::from(root));
        }
        Ok(out)
    }

    pub fn with_ratchet(mut self, ratchet: LinkRatchet) -> Self {
        self.ratchet = ratchet;
        self
    }

    /// Repo root used to verify links to files that are not in the snapshot (images, configs,
    /// files of languages without an adapter).
    pub fn with_repo_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.repo_root = Some(root.into());
        self
    }

    pub fn ratchet(&self) -> LinkRatchet {
        self.ratchet
    }

    pub fn repo_root(&self) -> Option<&Path> {
        self.repo_root.as_deref()
    }

    /// Partition `text` (file `rel`) into a container + its member symbols (refs / contracts are
    /// filled by [`Self::relink`]).
    pub(crate) fn build_file(
        rel: &str,
        text: &str,
        path_slug: &str,
    ) -> (Container, Vec<SymbolVersion>) {
        let cid = format!("ctr_md_{path_slug}");
        let part = parse::partition(text);
        let mut dedup = slug::AnchorDeduper::default();
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let mut names: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut stack: Vec<(u8, String)> = Vec::new();
        let mut syms = Vec::new();
        for (i, p) in part.parts.iter().enumerate() {
            let (display, namespace, id_tail) = match p.kind {
                PartKind::Frontmatter => (
                    "frontmatter".to_string(),
                    rel.to_string(),
                    "frontmatter".to_string(),
                ),
                PartKind::Preamble => (
                    "preamble".to_string(),
                    rel.to_string(),
                    "preamble".to_string(),
                ),
                PartKind::Section => {
                    while stack.last().is_some_and(|(l, _)| *l >= p.level) {
                        stack.pop();
                    }
                    let mut namespace = rel.to_string();
                    for (_, t) in &stack {
                        namespace.push_str(" > ");
                        namespace.push_str(t);
                    }
                    stack.push((p.level, p.title.clone()));
                    let anchor = dedup.anchor(&p.title);
                    (p.title.clone(), namespace, slug::id_slug(&anchor))
                }
            };
            let n = names
                .entry((namespace.clone(), display.clone()))
                .or_insert(0);
            let display = if *n == 0 {
                display
            } else {
                format!("{display}#{n}")
            };
            *n += 1;
            let base = format!("sym_md_{path_slug}__{id_tail}");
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
                kind: p.kind.as_str().into(),
                display_name: display,
                namespace,
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                body: text[p.start..p.end].to_string(),
                doc: String::new(),
                contract: Contract::new(LANGUAGE, ""),
                refs: BTreeSet::new(),
                order_rank,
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
        let mut ctr = Container::new(cid, LANGUAGE, "document", rel, true);
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        (ctr, syms)
    }

    /// Re-extract refs, contract and doc of every live Markdown symbol in `containers` (all
    /// Markdown containers when `None`) against `snapshot`, with IMPORT semantics: every broken
    /// link found becomes part of the section's baseline. Recomputes `snapshot_id`.
    pub fn relink(
        &self,
        snapshot: &mut Snapshot,
        containers: Option<&BTreeSet<ContainerId>>,
        root: Option<&Path>,
    ) {
        let root = root.or(self.repo_root.as_deref());
        Self::relink_with(snapshot, containers, Disk::Root(root));
    }

    /// [`Self::relink`] against the files `disk` describes.
    fn relink_with(
        snapshot: &mut Snapshot,
        containers: Option<&BTreeSet<ContainerId>>,
        disk: Disk<'_>,
    ) {
        let updates: Vec<(SymbolId, BTreeSet<DependencyEdge>, Contract, String)> = {
            let ctx = match disk {
                Disk::Root(root) => Ctx::for_import(snapshot, root),
                Disk::Empty => Ctx::for_in_memory_import(snapshot),
            };
            snapshot
                .live_symbols()
                .filter(|(_, sv)| sv.language == LANGUAGE)
                .filter(|(_, sv)| containers.is_none_or(|c| c.contains(&sv.container_id)))
                .map(|(sid, sv)| {
                    let report = ctx.link_report(sv);
                    let (contract, doc) = ctx.describe(sv);
                    (
                        sid.clone(),
                        refs_with_baseline(&report, None),
                        contract,
                        doc,
                    )
                })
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

    /// Import the files [`sace_host::WorkspaceDiscovery`] loaded (non-UTF-8 documents cannot
    /// round-trip through a `String` body, so they stay out).
    fn import_loaded(&self, root: &Path, loaded: &sace_host::Loaded) -> Result<Snapshot, String> {
        let mut snap = Self::build_loaded(loaded)?;
        self.relink(&mut snap, None, Some(root));
        Ok(snap)
    }

    /// [`Self::import_files`] of a root holding only `content` at `path`, read from memory: an
    /// off-snapshot link target does not exist, exactly as under such a scratch root.
    pub(crate) fn import_in_memory(path: &str, content: &str) -> Result<Snapshot, String> {
        let loaded = discover::discovery(Path::new("")).load_in_memory(path, content);
        let mut snap = Self::build_loaded(&loaded)?;
        Self::relink_with(&mut snap, None, Disk::Empty);
        Ok(snap)
    }

    /// The unlinked containers and symbols of `loaded`.
    fn build_loaded(loaded: &sace_host::Loaded) -> Result<Snapshot, String> {
        loaded.report("sace-adapter-md");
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
        Ok(snap)
    }

    /// Projected text of container `cid` plus its symbol map.
    fn project_text(snapshot: &Snapshot, cid: &str) -> (String, Vec<SymbolMapEntry>) {
        let mut text = String::new();
        let mut map = Vec::new();
        for sv in members(snapshot, cid) {
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        (text, map)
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

    /// The projection of `cid` must re-import to exactly its current members (kind + bytes).
    fn structure_diags(
        path: &str,
        mems: &[&SymbolVersion],
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        let text: String = mems.iter().map(|sv| sv.body.as_str()).collect();
        let part = parse::partition(&text);
        let same = part.parts.len() == mems.len()
            && part
                .parts
                .iter()
                .zip(mems)
                .all(|(p, sv)| p.kind.as_str() == sv.kind && text[p.start..p.end] == *sv.body);
        if same {
            return Vec::new();
        }
        // Blame a locally detectable defect, preferring the symbols this tx checks.
        let n = mems.len();
        let ordered = mems
            .iter()
            .enumerate()
            .filter(|(_, sv)| to_check.contains(&sv.symbol_id))
            .chain(
                mems.iter()
                    .enumerate()
                    .filter(|(_, sv)| !to_check.contains(&sv.symbol_id)),
            );
        for (i, sv) in ordered {
            if let Some(d) = Self::local_structure_issue(sv, i, n) {
                return vec![d];
            }
        }
        let first_bad = part
            .parts
            .iter()
            .zip(mems)
            .position(|(p, sv)| p.kind.as_str() != sv.kind || text[p.start..p.end] != *sv.body)
            .unwrap_or_else(|| n.min(part.parts.len()).saturating_sub(1));
        let blame = mems.get(first_bad).or(mems.last());
        blame
            .map(|sv| {
                vec![Self::diag(
                    &sv.symbol_id,
                    1,
                    format!(
                        "`{path}` no longer re-imports to the same Markdown symbols at `{}` (projection would split or merge sections)",
                        sv.display_name
                    ),
                    "keep exactly one heading per section body (new headings go in new symbols via create_symbol), end every body with a newline and close every code fence",
                )]
            })
            .unwrap_or_default()
    }

    fn local_structure_issue(sv: &SymbolVersion, index: usize, count: usize) -> Option<Diagnostic> {
        let id = sv.symbol_id.as_str();
        let Some(kind) = PartKind::from_kind(&sv.kind) else {
            return Some(Self::diag(
                id,
                1,
                format!("unknown Markdown symbol kind `{}`", sv.kind),
                "use kind `section`, `preamble` or `frontmatter`",
            ));
        };
        if sv.body.is_empty() {
            return Some(Self::diag(
                id,
                1,
                "empty Markdown symbol body".into(),
                "delete the symbol instead of emptying it",
            ));
        }
        if kind == PartKind::Section && model::section_heading(&sv.body).is_none() {
            return Some(Self::diag(
                id,
                1,
                "a section body must start with an ATX heading line (`#` .. `######` + space + title)".into(),
                "restore the heading line, or merge the text into the previous section",
            ));
        }
        let alone = parse::partition(&sv.body);
        let expected_kind_only = alone.parts.len() == 1 && alone.parts[0].kind == kind;
        if !expected_kind_only && let Some(extra) = alone.parts.get(1) {
            let line = parse::line_of(&sv.body, extra.start);
            return Some(Self::diag(
                id,
                line,
                format!(
                    "body contains another heading `{}` (line {line}): one section per symbol",
                    parse::strip_eol(sv.body[extra.start..].lines().next().unwrap_or_default())
                ),
                "move the new heading and its text into a new symbol (create_symbol with after_symbol_id)",
            ));
        }
        let mut fences = parse::FenceTracker::default();
        let mut open_line = 0u32;
        for (k, line) in sv.body.split_inclusive('\n').enumerate() {
            let was_open = fences.is_open();
            fences.step(line);
            if !was_open && fences.is_open() {
                open_line = u32::try_from(k + 1).unwrap_or(u32::MAX);
            }
        }
        if fences.is_open() && index + 1 < count {
            return Some(Self::diag(
                id,
                open_line,
                "unclosed code fence: it would swallow every following section on re-import".into(),
                "close the fence with a matching ``` / ~~~ line",
            ));
        }
        if index + 1 < count && !sv.body.ends_with('\n') {
            return Some(Self::diag(
                id,
                parse::line_of(&sv.body, sv.body.len()),
                "body must end with a newline (the next section's heading would join this line)"
                    .into(),
                "append `\\n` to the body",
            ));
        }
        if kind != PartKind::Section && index > usize::from(kind == PartKind::Preamble && count > 0)
        {
            return Some(Self::diag(
                id,
                1,
                format!("a `{}` symbol must open the file", kind.as_str()),
                "move it to the top of the container, or make it a section",
            ));
        }
        None
    }

    fn frontmatter_diags(path: &str, mems: &[&SymbolVersion]) -> Vec<Diagnostic> {
        let Some(first) = mems.first() else {
            return Vec::new();
        };
        let text: String = mems.iter().map(|sv| sv.body.as_str()).collect();
        let part = parse::partition(&text);
        let mut out = Vec::new();
        if part.unclosed_frontmatter {
            out.push(Self::diag(
                &first.symbol_id,
                1,
                format!("`{path}`: frontmatter opened with `---` on line 1 is never closed"),
                "add a closing `---` line after the frontmatter fields",
            ));
            return out;
        }
        if !path.to_ascii_lowercase().ends_with(".mdc")
            || first.kind != PartKind::Frontmatter.as_str()
        {
            return out;
        }
        let fm = frontmatter::parse(&first.body);
        for (line, msg) in &fm.errors {
            out.push(Self::diag(
                &first.symbol_id,
                *line,
                format!("`{path}`: invalid YAML frontmatter: {msg}"),
                "Cursor rule frontmatter is `key: value` lines (description, globs, alwaysApply)",
            ));
        }
        for (line, msg, fix) in frontmatter::cursor_rule_errors(&fm) {
            out.push(Self::diag(
                &first.symbol_id,
                line,
                format!("`{path}`: {msg}"),
                fix,
            ));
        }
        out
    }

    fn link_diag(&self, sv: &SymbolVersion, b: &BrokenLink) -> Diagnostic {
        let why = match self.ratchet {
            LinkRatchet::BaselineDelta => {
                "newly broken link (not in this section's baseline; ratchet: baseline-delta)"
            }
            LinkRatchet::TouchedSection => {
                "broken link in a checked section (ratchet: touched-section)"
            }
            LinkRatchet::Strict => "broken link (ratchet: strict)",
        };
        Self::diag(
            &sv.symbol_id,
            b.line,
            format!("{why}: `{}`: {}", b.key, b.reason),
            b.suggestion.clone(),
        )
    }

    fn validate_container(
        &self,
        ctx: &Ctx<'_>,
        cid: &str,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        let path = ctx.path_of(cid).unwrap_or(cid);
        let mems = members(ctx.snap, cid);
        let mut out = Self::structure_diags(path, &mems, to_check);
        out.extend(Self::frontmatter_diags(path, &mems));
        for sv in &mems {
            let checked = to_check.contains(&sv.symbol_id);
            if !checked && self.ratchet != LinkRatchet::Strict {
                continue;
            }
            let report = ctx.link_report(sv);
            let baseline =
                (self.ratchet == LinkRatchet::BaselineDelta).then(|| baseline_keys(&sv.refs));
            for b in &report.broken {
                if baseline.as_ref().is_some_and(|keys| keys.contains(&b.key)) {
                    continue;
                }
                out.push(self.link_diag(sv, b));
            }
        }
        out
    }

    /// Analyze `symbol` against `overlay` (baseline-ratcheted refs, contract, doc).
    fn analyze(&self, overlay: &Snapshot, symbol: &SymbolVersion) -> SymbolAnalysis {
        let ctx = Ctx::new(overlay, self.repo_root.as_deref());
        let report = ctx.link_report(symbol);
        let baseline = baseline_keys(&symbol.refs);
        let refs = refs_with_baseline(&report, Some(&baseline));
        let (contract, doc) = if overlay
            .symbols
            .get(&symbol.symbol_id)
            .is_some_and(|s| s.container_id == symbol.container_id)
        {
            ctx.describe(symbol)
        } else {
            model::describe_with(symbol, || None)
        };
        SymbolAnalysis {
            refs,
            contract,
            doc: Some(doc),
        }
    }
}

impl LanguageAdapter for MarkdownAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }

    /// Markdown symbols whose stored edges point at a symbol this tx deletes are re-analysed (a
    /// soft code mention simply drops; a link to a deleted section becomes a reported broken link
    /// instead of a dangling edge).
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
            let analysis = self.analyze(&overlay, sv);
            if analysis.refs != sv.refs {
                let mut next = sv.clone();
                next.refs = analysis.refs;
                next.rehash();
                out.insert(next.symbol_id.clone(), next);
            }
        }
        out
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

    /// Markdown sections linking to a Markdown `target`. Code targets impact nothing here: doc
    /// mentions of code are soft (a deleted code symbol is handled by `compute_derived_writes`),
    /// so a code-only tx is never rejected for a doc nobody edited.
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        self.impacted_many(snapshot, &BTreeSet::from([target.clone()]))
    }

    fn impacted_many(
        &self,
        snapshot: &Snapshot,
        targets: &BTreeSet<SymbolId>,
    ) -> BTreeSet<SymbolId> {
        let sections: BTreeSet<&SymbolId> = targets
            .iter()
            .filter(|target| {
                let symbol = snapshot.symbols.get(*target);
                symbol.is_none_or(|t| t.language == LANGUAGE)
            })
            .collect();
        if sections.is_empty() {
            return BTreeSet::new();
        }
        snapshot
            .live_symbols()
            .filter(|(sid, sv)| {
                sv.language == LANGUAGE
                    && sv.refs.iter().any(|e| {
                        e.kind != EdgeKind::Unresolved && e.to != **sid && sections.contains(&e.to)
                    })
            })
            .map(|(sid, _)| sid.clone())
            .collect()
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let ctx = Ctx::new(overlay_snapshot, self.repo_root.as_deref());
        let mut containers: BTreeSet<&ContainerId> = BTreeSet::new();
        for sid in to_check {
            if let Some(sv) = overlay_snapshot.symbols.get(sid)
                && sv.alive
                && sv.language == LANGUAGE
                && overlay_snapshot.containers.contains_key(&sv.container_id)
            {
                containers.insert(&sv.container_id);
            }
        }
        let mut diags = Vec::new();
        for cid in containers {
            diags.extend(self.validate_container(&ctx, cid, to_check));
        }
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
        let (text, map) = Self::project_text(snapshot, container_id);
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    /// Section bodies own their separators: write the whole projection when it covers the exact
    /// base file (#230).
    fn splice_policy(&self, _language: &str) -> SplicePolicy {
        SplicePolicy::WholeProjection
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let a = self.analyze(overlay_snapshot, symbol);
        Ok((a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        Ok(self.analyze(overlay_snapshot, symbol))
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let part = parse::partition(body);
        let fail = |line: u32, message: String| ParsedSymbol {
            ok: false,
            syntax_error: Some(SyntaxError { line, message }),
            ..ParsedSymbol::default()
        };
        if part.unclosed_frontmatter {
            return Ok(fail(
                1,
                "frontmatter opened with `---` is never closed".into(),
            ));
        }
        match part.parts.as_slice() {
            [] => Ok(fail(1, "empty Markdown body".into())),
            [p] => {
                let display = match p.kind {
                    PartKind::Section => p.title.clone(),
                    k => k.as_str().to_string(),
                };
                let probe = SymbolVersion {
                    symbol_id: String::new(),
                    alive: true,
                    language: LANGUAGE.into(),
                    kind: p.kind.as_str().into(),
                    display_name: display.clone(),
                    namespace: String::new(),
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
                    source_line: None,
                };
                let (contract, doc) = model::describe_with(&probe, || None);
                Ok(ParsedSymbol {
                    ok: true,
                    kind: Some(p.kind.as_str().into()),
                    namespace: None,
                    display_name: Some(display),
                    visibility: Some("public".into()),
                    contract: Some(contract),
                    doc: Some(doc),
                    syntax_error: None,
                })
            }
            [_, second, ..] => {
                let line = parse::line_of(body, second.start);
                Ok(fail(
                    line,
                    format!(
                        "body holds more than one Markdown symbol (another starts at line {line})"
                    ),
                ))
            }
        }
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let root = Path::new(repo_root);
        let loaded = discover::discovery(root).load_repo()?;
        self.import_loaded(root, &loaded)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let root = Path::new(repo_root);
        let loaded = discover::discovery(root).load_files(rel_paths)?;
        self.import_loaded(root, &loaded)
    }

    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        Ok(Self::import_in_memory(path, content)?)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_engine::visibility_is_one_of(&symbol.visibility, &["public"])
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        is_markdown_path(path).then(|| LANGUAGE.to_string())
    }

    /// Code-shaped backtick mentions (`CommitEngine`, `Type::method`, `snake_case()`): every
    /// live declaration of such a name contains it in its body, so seeding the slice with these
    /// body hits makes the "unique live symbol" check complete even on closure slices.
    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        const MAX_PATTERNS: usize = 32;
        if symbol.language != LANGUAGE {
            return Vec::new();
        }
        let (_, spans) = links::scan(&symbol.body);
        let mut out = BTreeSet::new();
        for span in spans {
            let Some(segs) = links::identifier_path(&span.text) else {
                continue;
            };
            let qualified = segs.len() > 1 || span.text.trim_end().ends_with("()");
            if let Some(last) = segs.last()
                && last.chars().count() >= 3
                && (qualified || last.contains('_') || last.chars().skip(1).any(char::is_uppercase))
            {
                out.insert(last.clone());
            }
            if out.len() >= MAX_PATTERNS {
                break;
            }
        }
        out.into_iter().collect()
    }

    fn local_analysis(
        &self,
        symbol: &SymbolVersion,
        container: &Container,
    ) -> Option<sace_engine::adapter::LocalAnalysis> {
        if symbol.language != LANGUAGE {
            return None;
        }
        let (found, spans) = links::scan(&symbol.body);
        let mut inputs = sace_engine::adapter::LocalAnalysis::default();
        let path = |target| match links::classify(target, &container.path_meta) {
            links::Target::Path { path, .. } => Some(path),
            _ => None,
        };
        inputs
            .paths
            .extend(found.iter().filter_map(|link| path(&link.target)));
        for span in &spans {
            let text = span.text.trim();
            if text.contains('/') && !text.contains(char::is_whitespace) {
                inputs
                    .paths
                    .insert(links::normalize(text.trim_start_matches("./")));
                inputs.paths.extend(path(text));
            } else if let Some(parts) = links::identifier_path(text)
                && let Some(name) = parts.last()
                && (parts.len() > 1 || name.chars().count() >= 3)
            {
                inputs.names.insert(name.clone());
            }
        }
        Some(inputs)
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
        let md: BTreeSet<ContainerId> = partial
            .containers
            .iter()
            .filter(|(_, c)| c.language == LANGUAGE)
            .map(|(id, _)| id.clone())
            .collect();
        self.relink(&mut view, Some(&md), None);
        for (sid, sv) in &mut partial.symbols {
            if let Some(linked) = view.symbols.get(sid) {
                sv.clone_from(linked);
            }
        }
        partial.compute_id();
        Ok(())
    }

    fn rename_symbol_body(
        &self,
        _language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        Ok(rename::rename_in_markdown(
            body,
            old_name,
            new_name,
            is_definition,
        ))
    }

    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[sace_engine::ContainerMoveRequest],
    ) -> Result<sace_engine::MovePlan, String> {
        move_containers::plan(snapshot, moves)
    }
}

#[cfg(test)]
mod tests;
