//! Snapshot-level Markdown model: a container's live sections and their GitHub anchors, link
//! resolution (snapshot first, then disk under `repo_root`), soft code-span references and the
//! per-symbol contract / doc extraction shared by import, `analyze_symbol` and validation.

use crate::frontmatter;
use crate::links::{self, CodeSpan, Link, Target};
use crate::parse::{self, PartKind};
use crate::slug::{self, AnchorDeduper};
use sace_model::{
    ContainerId, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion,
};
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

/// Language name of every Markdown / Cursor-rule symbol and container.
pub const LANGUAGE: &str = "markdown";

/// `EdgeKind::Unresolved` edge prefix recording a link to a Markdown file that exists on disk
/// but is not part of the snapshot (e.g. gitignored): never turned into a speculative edge.
pub const OFF_SNAPSHOT_LINK_PREFIX: &str = "md-offsnapshot-link:";

/// `EdgeKind::Unresolved` edge prefix recording an accepted (pre-existing) broken link: the
/// per-section baseline of the `baseline-delta` link ratchet (`md-broken-link:<target>`).
pub const BROKEN_LINK_PREFIX: &str = "md-broken-link:";

/// Doc cap (characters) for BM25 search text.
pub(crate) const DOC_CAP: usize = 240;

/// Whether `path` is a Markdown / Cursor rule file.
pub fn is_markdown_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("mdc"))
}

/// Live members of container `cid` in projection order `(order_rank, symbol_id)`.
pub(crate) fn members<'a>(snap: &'a Snapshot, cid: &str) -> Vec<&'a SymbolVersion> {
    let mut seen = BTreeSet::new();
    let mut out = snap.live_symbols_in_container(cid);
    out.retain(|symbol| seen.insert(symbol.symbol_id.as_str()));
    out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    out
}

/// `(level, title)` of a section body's first line.
pub(crate) fn section_heading(body: &str) -> Option<(u8, String)> {
    body.split_inclusive('\n')
        .next()
        .and_then(parse::atx_heading)
}

/// Explicit HTML anchors (`<a name="x">`, `id="x"`) in `body`, outside fenced code.
fn html_anchors(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut fences = parse::FenceTracker::default();
    for line in body.split_inclusive('\n') {
        if fences.step(line) || !line.contains('<') {
            continue;
        }
        for attr in ["name=\"", "id=\""] {
            let mut rest = line;
            while let Some(i) = rest.find(attr) {
                let after = &rest[i + attr.len()..];
                if let Some(end) = after.find('"') {
                    out.push(after[..end].to_string());
                    rest = &after[end..];
                } else {
                    break;
                }
            }
        }
    }
    out
}

/// A Markdown file only present on disk (outside the snapshot or the closure slice), imported
/// exactly as `import_repo` would: its anchors and the deterministic ids of its symbols.
#[derive(Debug, Clone)]
pub(crate) struct DiskDoc {
    pub(crate) anchors: Anchors,
    pub(crate) first: Option<SymbolId>,
}

impl DiskDoc {
    fn load(rel: &str, text: &str) -> Self {
        let hash = sace_model::sha256_hex(rel.as_bytes());
        let (_, syms) = crate::MarkdownAdapter::build_file(rel, text, &hash);
        let refs: Vec<&SymbolVersion> = syms.iter().collect();
        Self {
            anchors: Anchors::build(&refs),
            first: syms.first().map(|s| s.symbol_id.clone()),
        }
    }
}

/// Anchor table of one Markdown container: `anchor -> owning symbol`, plus each section's
/// `(level, anchor)`.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Anchors {
    pub(crate) by_anchor: BTreeMap<String, SymbolId>,
    pub(crate) of_symbol: BTreeMap<SymbolId, (u8, String)>,
}

impl Anchors {
    pub(crate) fn build(members: &[&SymbolVersion]) -> Self {
        let mut dedup = AnchorDeduper::default();
        let mut out = Self::default();
        for sv in members {
            if sv.kind == PartKind::Section.as_str()
                && let Some((level, title)) = section_heading(&sv.body)
            {
                let anchor = dedup.anchor(&title);
                out.by_anchor
                    .entry(anchor.clone())
                    .or_insert_with(|| sv.symbol_id.clone());
                out.of_symbol.insert(sv.symbol_id.clone(), (level, anchor));
            }
        }
        for sv in members {
            for a in html_anchors(&sv.body) {
                out.by_anchor
                    .entry(a)
                    .or_insert_with(|| sv.symbol_id.clone());
            }
        }
        out
    }

    fn find(&self, anchor: &str) -> Option<&SymbolId> {
        self.by_anchor
            .get(anchor)
            .or_else(|| self.by_anchor.get(&anchor.to_lowercase()))
    }
}

/// Outcome of checking one explicit link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkCheck {
    /// External / template / empty: not checked.
    Ignored,
    /// Resolves; `Some` when it lands on a snapshot symbol (a `References` edge).
    Ok(Option<SymbolId>),
    /// Does not resolve.
    Broken { reason: String, suggestion: String },
    /// A Markdown file on disk that this snapshot does not contain. `speculative` is the id an
    /// import of that file gives the target (only for files `discover` imports, and never at
    /// import time): on a closure slice it makes the engine seed the real container.
    OffSnapshot { speculative: Option<SymbolId> },
}

/// A broken explicit link inside one symbol body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BrokenLink {
    /// Baseline key: the link target exactly as written.
    pub(crate) key: String,
    /// 1-based line within the symbol body.
    pub(crate) line: u32,
    pub(crate) reason: String,
    pub(crate) suggestion: String,
}

/// Every edge and broken link of one symbol body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LinkReport {
    pub(crate) edges: BTreeSet<DependencyEdge>,
    pub(crate) broken: Vec<BrokenLink>,
    /// Links (as written) to Markdown files outside the snapshot, kept unresolved.
    pub(crate) off_snapshot: BTreeSet<String>,
}

fn prefixed_keys(refs: &BTreeSet<DependencyEdge>, prefix: &str) -> BTreeSet<String> {
    refs.iter()
        .filter(|e| e.kind == EdgeKind::Unresolved)
        .filter_map(|e| e.to.strip_prefix(prefix))
        .map(ToString::to_string)
        .collect()
}

/// Accepted broken-link keys (`md-broken-link:` edges) stored on `refs`.
pub(crate) fn baseline_keys(refs: &BTreeSet<DependencyEdge>) -> BTreeSet<String> {
    prefixed_keys(refs, BROKEN_LINK_PREFIX)
}

/// `refs` to store for a symbol: resolved edges plus one `md-broken-link:` edge per broken link
/// that is ALSO in `baseline` (`None` = import: every broken link becomes baseline). Fixed links
/// drop out and never come back: the downward ratchet.
pub(crate) fn refs_with_baseline(
    report: &LinkReport,
    baseline: Option<&BTreeSet<String>>,
) -> BTreeSet<DependencyEdge> {
    let mut refs = report.edges.clone();
    for key in &report.off_snapshot {
        refs.insert(DependencyEdge {
            to: format!("{OFF_SNAPSHOT_LINK_PREFIX}{key}"),
            kind: EdgeKind::Unresolved,
        });
    }
    for b in &report.broken {
        if baseline.is_none_or(|keys| keys.contains(&b.key)) {
            refs.insert(DependencyEdge {
                to: format!("{BROKEN_LINK_PREFIX}{}", b.key),
                kind: EdgeKind::Unresolved,
            });
        }
    }
    refs
}

struct CodeIndex<'a> {
    by_name: BTreeMap<String, Vec<&'a SymbolVersion>>,
}

impl<'a> CodeIndex<'a> {
    fn build(snap: &'a Snapshot) -> Self {
        let mut by_name: BTreeMap<String, Vec<&SymbolVersion>> = BTreeMap::new();
        for (_, sv) in snap.live_symbols() {
            if sv.language == LANGUAGE {
                continue;
            }
            let name = sv.display_name.as_str();
            by_name.entry(name.to_string()).or_default().push(sv);
            for sep in ["::", "."] {
                if let Some((_, last)) = name.rsplit_once(sep) {
                    by_name.entry(last.to_string()).or_default().push(sv);
                }
            }
        }
        Self { by_name }
    }

    fn get(&self, key: &str) -> &[&'a SymbolVersion] {
        self.by_name.get(key).map_or(&[], Vec::as_slice)
    }
}

fn words_of(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
}

/// Resolution context over one snapshot (the overlay of a tx, or a fresh import).
pub(crate) struct Ctx<'a> {
    pub(crate) snap: &'a Snapshot,
    root: Option<&'a Path>,
    by_path: BTreeMap<&'a str, &'a ContainerId>,
    anchors: RefCell<BTreeMap<ContainerId, Anchors>>,
    disk_docs: RefCell<BTreeMap<String, Option<DiskDoc>>>,
    code: OnceCell<CodeIndex<'a>>,
    indexed_targets: Option<&'a LinkTargets>,
    indexed_path_exists: Option<&'a dyn Fn(&str) -> bool>,
    /// Emit speculative edges for off-snapshot targets (`false` while importing).
    speculate: bool,
    /// The disk under the (virtual) root holds nothing but the snapshot's own files: an
    /// in-memory import, exactly like importing from a scratch root holding only them.
    empty_disk: bool,
}

/// Link targets derived separately from the Markdown bodies being checked.
#[derive(Debug, Default)]
pub(crate) struct LinkTargets {
    pub(crate) anchors: BTreeMap<ContainerId, Anchors>,
    pub(crate) first_members: BTreeMap<ContainerId, SymbolId>,
}

impl<'a> Ctx<'a> {
    pub(crate) fn new(snap: &'a Snapshot, root: Option<&'a Path>) -> Self {
        let by_path = snap
            .containers
            .iter()
            .map(|(cid, c)| (c.path_meta.as_str(), cid))
            .collect();
        Self {
            snap,
            root,
            by_path,
            anchors: RefCell::new(BTreeMap::new()),
            disk_docs: RefCell::new(BTreeMap::new()),
            code: OnceCell::new(),
            indexed_targets: None,
            indexed_path_exists: None,
            speculate: true,
            empty_disk: false,
        }
    }

    /// Import-time context: the snapshot is complete, so an off-snapshot target never exists.
    pub(crate) fn for_import(snap: &'a Snapshot, root: Option<&'a Path>) -> Self {
        Self {
            speculate: false,
            ..Self::new(snap, root)
        }
    }

    /// Resolve import edges with a path catalogue, pre-extracted document targets, and
    /// only the code declarations a document can name.
    pub(crate) fn for_indexed_import(
        snap: &'a Snapshot,
        root: &'a Path,
        targets: &'a LinkTargets,
        path_exists: &'a dyn Fn(&str) -> bool,
    ) -> Self {
        Self {
            indexed_targets: Some(targets),
            indexed_path_exists: Some(path_exists),
            ..Self::for_import(snap, Some(root))
        }
    }

    /// [`Self::for_import`] of files held in memory: no disk is read, and an off-snapshot target
    /// does not exist (the root a scratch import would use holds only the snapshot's files).
    pub(crate) fn for_in_memory_import(snap: &'a Snapshot) -> Self {
        Self {
            empty_disk: true,
            ..Self::for_import(snap, None)
        }
    }

    pub(crate) fn path_of(&self, cid: &str) -> Option<&'a str> {
        self.snap.containers.get(cid).map(|c| c.path_meta.as_str())
    }

    pub(crate) fn anchors(&self, cid: &str) -> Anchors {
        if let Some(targets) = self.indexed_targets {
            return targets.anchors.get(cid).cloned().unwrap_or_default();
        }
        if let Some(a) = self.anchors.borrow().get(cid) {
            return a.clone();
        }
        let built = Anchors::build(&members(self.snap, cid));
        self.anchors
            .borrow_mut()
            .insert(cid.to_string(), built.clone());
        built
    }

    fn first_member(&self, cid: &str) -> Option<SymbolId> {
        if let Some(targets) = self.indexed_targets {
            return targets.first_members.get(cid).cloned();
        }
        members(self.snap, cid)
            .first()
            .map(|sv| sv.symbol_id.clone())
    }

    fn disk_doc(&self, rel: &str) -> Option<DiskDoc> {
        if let Some(hit) = self.disk_docs.borrow().get(rel) {
            return hit.clone();
        }
        let loaded = self
            .root
            .filter(|root| {
                sace_host::WorkspaceDiscovery::new(*root)
                    .check_path(rel)
                    .is_ok()
            })
            .and_then(|root| std::fs::read(root.join(rel)).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(|text| DiskDoc::load(rel, &text));
        self.disk_docs
            .borrow_mut()
            .insert(rel.to_string(), loaded.clone());
        loaded
    }

    fn dir_in_snapshot(&self, dir: &str) -> bool {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        self.by_path
            .range(prefix.as_str()..)
            .next()
            .is_some_and(|(p, _)| p.starts_with(&prefix))
    }

    fn suggest_anchor(anchor: &str, anchors: &Anchors, file: &str) -> String {
        let best = anchors
            .by_anchor
            .keys()
            .min_by_key(|a| (slug::edit_distance(anchor, a), (*a).clone()));
        match best {
            Some(b) => format!("did you mean `{file}#{b}`? (or restore the heading)"),
            None => format!("`{file}` has no headings; link to the file without `#{anchor}`"),
        }
    }

    /// Check one explicit link target written in container `from_cid`.
    pub(crate) fn check_link(&self, from_cid: &str, target: &str) -> LinkCheck {
        let from_path = self.path_of(from_cid).unwrap_or_default();
        match links::classify(target, from_path) {
            Target::Ignored => LinkCheck::Ignored,
            Target::Local { anchor } => {
                let anchors = self.anchors(from_cid);
                match anchors.find(&anchor) {
                    Some(sid) => LinkCheck::Ok(Some(sid.clone())),
                    None => LinkCheck::Broken {
                        reason: format!("no heading `#{anchor}` in this file"),
                        suggestion: Self::suggest_anchor(&anchor, &anchors, ""),
                    },
                }
            }
            Target::Path {
                path,
                anchor,
                is_dir,
            } => self.check_path(&path, anchor.as_deref(), is_dir),
        }
    }

    fn check_path(&self, path: &str, anchor: Option<&str>, is_dir: bool) -> LinkCheck {
        if let Some(cid) = self.by_path.get(path).copied() {
            let is_md = self
                .snap
                .containers
                .get(cid)
                .is_some_and(|c| c.language == LANGUAGE);
            return match anchor {
                Some(a) if is_md => {
                    let anchors = self.anchors(cid);
                    match anchors.find(a) {
                        Some(sid) => LinkCheck::Ok(Some(sid.clone())),
                        None => LinkCheck::Broken {
                            reason: format!("no heading `#{a}` in `{path}`"),
                            suggestion: Self::suggest_anchor(a, &anchors, path),
                        },
                    }
                }
                // Code files: `#L10`-style anchors are not checked.
                _ => LinkCheck::Ok(self.first_member(cid)),
            };
        }
        if self.dir_in_snapshot(path) {
            return LinkCheck::Ok(None);
        }
        if self.empty_disk {
            // Only the root directory itself exists besides the snapshot's files.
            return if path.is_empty() || path == "." {
                LinkCheck::Ok(None)
            } else {
                Self::missing_on_disk(path, self.suggest_path(path))
            };
        }
        let Some(root) = self.root else {
            // No repo root: only a Markdown target can be known to be missing.
            return if is_markdown_path(path) && !is_dir {
                LinkCheck::Broken {
                    reason: format!("`{path}` is not a Markdown file in the snapshot"),
                    suggestion: "fix the relative path, or create the file first".into(),
                }
            } else {
                LinkCheck::Ok(None)
            };
        };
        let exists = self.indexed_path_exists.map_or_else(
            || {
                sace_host::pinned_source_path_exists(path)
                    .unwrap_or_else(|| sace_host::workspace_path_exists(root, path))
            },
            |exists| path.is_empty() || exists(path),
        );
        if !exists {
            return Self::missing_on_disk(path, self.suggest_path(path));
        }
        if !is_markdown_path(path) {
            return LinkCheck::Ok(None);
        }
        let Some(doc) = self.disk_doc(path) else {
            return LinkCheck::Ok(None);
        };
        // The target is on disk but not in this (closure-sliced) snapshot: link to the
        // deterministic id its import produced, so the engine seeds its container into the
        // Phase 1 / re-analysis slices and the link is re-checked against the real SACE head.
        let target = match anchor {
            Some(a) => match doc.anchors.find(a) {
                Some(sid) => Some(sid.clone()),
                None => {
                    return LinkCheck::Broken {
                        reason: format!("no heading `#{a}` in `{path}`"),
                        suggestion: Self::suggest_anchor(a, &doc.anchors, path),
                    };
                }
            },
            None => doc.first,
        };
        let importable = self.speculate
            && self
                .root
                .is_some_and(|r| crate::discover::importable(r, path));
        LinkCheck::OffSnapshot {
            speculative: target.filter(|_| importable),
        }
    }

    fn missing_on_disk(path: &str, suggestion: String) -> LinkCheck {
        LinkCheck::Broken {
            reason: format!("`{path}` does not exist (neither in the SACE snapshot nor on disk)"),
            suggestion,
        }
    }

    fn suggest_path(&self, path: &str) -> String {
        // Indexed import stores only the unresolved target, never a diagnostic suggestion.
        if self.indexed_targets.is_some() {
            return String::new();
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        let same_name: Vec<&str> = self
            .by_path
            .keys()
            .copied()
            .filter(|p| p.rsplit('/').next() == Some(name))
            .take(3)
            .collect();
        if same_name.is_empty() {
            "fix the relative path (resolved against the linking file's directory), or create the file".into()
        } else {
            format!(
                "did you mean {}?",
                same_name
                    .iter()
                    .map(|p| format!("`{p}`"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            )
        }
    }

    /// Soft code reference of a code span: a unique live non-Markdown symbol (`Name`,
    /// `Type::method`, `obj.method`) or a snapshot file path. Ambiguous / unknown: `None`.
    pub(crate) fn resolve_code_span(
        &self,
        from_cid: &str,
        span: &str,
        prior: &BTreeSet<DependencyEdge>,
    ) -> Option<SymbolId> {
        let t = span.trim();
        if t.contains('/') && !t.contains(char::is_whitespace) {
            let from_path = self.path_of(from_cid).unwrap_or_default();
            let rel = links::normalize(t.trim_start_matches("./"));
            let candidates = [
                rel.clone(),
                match links::classify(t, from_path) {
                    Target::Path { path, .. } => path,
                    _ => String::new(),
                },
            ];
            return candidates.iter().find_map(|p| {
                let cid = self.by_path.get(p.as_str())?;
                self.first_member(cid)
            });
        }
        let segs = links::identifier_path(t)?;
        let last = segs.last()?;
        if segs.len() == 1 && last.chars().count() < 3 {
            return None;
        }
        let code = self.code.get_or_init(|| CodeIndex::build(self.snap));
        let mut cands: BTreeMap<&str, &SymbolVersion> = BTreeMap::new();
        if segs.len() == 1 {
            for sv in code.get(last) {
                if sv.display_name == *last {
                    cands.insert(&sv.symbol_id, sv);
                }
            }
        } else {
            let qual = &segs[segs.len() - 2];
            for key in [segs.join("::"), segs.join(".")] {
                for sv in code.get(&key) {
                    cands.insert(&sv.symbol_id, sv);
                }
            }
            for sv in code.get(last) {
                let parent_named = sv
                    .parent_id
                    .as_ref()
                    .and_then(|p| self.snap.symbols.get(p))
                    .is_some_and(|p| p.display_name == *qual);
                let ns_named = words_of(&sv.namespace).any(|w| w == qual);
                let dn_named = words_of(&sv.display_name).any(|w| w == qual);
                if parent_named || ns_named || dn_named {
                    cands.insert(&sv.symbol_id, sv);
                }
            }
        }
        match cands.len() {
            1 => cands.keys().next().map(|k| (*k).to_string()),
            0 => None,
            _ => {
                // Ambiguous: keep a previously resolved edge if exactly one candidate has one.
                let kept: Vec<&&str> = cands
                    .keys()
                    .filter(|k| {
                        prior.iter().any(|e| {
                            e.to == **k
                                && matches!(e.kind, EdgeKind::DocLink | EdgeKind::References)
                        })
                    })
                    .collect();
                (kept.len() == 1).then(|| (*kept[0]).to_string())
            }
        }
    }

    /// Edges and broken links of `sv` (a member of `sv.container_id`).
    pub(crate) fn link_report(&self, sv: &SymbolVersion) -> LinkReport {
        if sv.kind == PartKind::Frontmatter.as_str() {
            return LinkReport::default();
        }
        let (found, spans) = links::scan(&sv.body);
        self.link_inputs(&sv.container_id, &sv.symbol_id, &sv.refs, &found, &spans)
    }

    pub(crate) fn link_inputs(
        &self,
        container: &str,
        symbol: &str,
        prior: &BTreeSet<DependencyEdge>,
        found: &[Link],
        spans: &[CodeSpan],
    ) -> LinkReport {
        let mut report = LinkReport::default();
        let known_off = prefixed_keys(prior, OFF_SNAPSHOT_LINK_PREFIX);
        for link in found {
            match self.check_link(container, &link.target) {
                LinkCheck::Ignored | LinkCheck::Ok(None) => {}
                LinkCheck::Ok(Some(to)) => {
                    if to != symbol {
                        report.edges.insert(DependencyEdge {
                            to,
                            kind: EdgeKind::DocLink,
                        });
                    }
                }
                LinkCheck::OffSnapshot { speculative } => {
                    let key = link.target.trim().to_string();
                    match speculative.filter(|_| !known_off.contains(&key)) {
                        Some(to) => {
                            report.edges.insert(DependencyEdge {
                                to,
                                kind: EdgeKind::DocLink,
                            });
                        }
                        None => {
                            report.off_snapshot.insert(key);
                        }
                    }
                }
                LinkCheck::Broken { reason, suggestion } => report.broken.push(BrokenLink {
                    key: link.target.trim().to_string(),
                    line: link.line,
                    reason,
                    suggestion,
                }),
            }
        }
        for span in spans {
            if let Some(to) = self.resolve_code_span(container, &span.text, prior)
                && to != symbol
            {
                report.edges.insert(DependencyEdge {
                    to,
                    kind: EdgeKind::DocLink,
                });
            }
        }
        report
    }

    /// Contract surface and cleaned doc of `sv`, with its anchor deduplicated against the other
    /// sections of its container in this snapshot.
    pub(crate) fn describe(&self, sv: &SymbolVersion) -> (Contract, String) {
        describe_with(sv, || {
            self.anchors(&sv.container_id)
                .of_symbol
                .get(&sv.symbol_id)
                .cloned()
        })
    }
}

/// [`Ctx::describe`] with an injected `(level, anchor)` lookup (`None`: undeduplicated slug).
pub(crate) fn describe_with(
    sv: &SymbolVersion,
    anchor_of: impl FnOnce() -> Option<(u8, String)>,
) -> (Contract, String) {
    match PartKind::from_kind(&sv.kind) {
        Some(PartKind::Frontmatter) => {
            let fm = frontmatter::parse(&sv.body);
            let mut surface = String::from("frontmatter");
            let description = frontmatter::scalar(&fm, "description").unwrap_or_default();
            let globs = frontmatter::globs(&fm);
            if !description.is_empty() {
                let _ = write!(surface, "\ndescription: {description}");
            }
            if !globs.is_empty() {
                let _ = write!(surface, "\nglobs: {}", globs.join(", "));
            }
            if let Some(a) = frontmatter::scalar(&fm, "alwaysApply") {
                let _ = write!(surface, "\nalwaysApply: {a}");
            }
            let mut doc = description.to_string();
            if !globs.is_empty() {
                if !doc.is_empty() {
                    doc.push(' ');
                }
                let _ = write!(doc, "(globs: {})", globs.join(", "));
            }
            (
                Contract::new(LANGUAGE, surface),
                parse::cap_chars(&doc, DOC_CAP),
            )
        }
        Some(PartKind::Section) => {
            let heading = section_heading(&sv.body);
            let (level, anchor) = anchor_of()
                .or_else(|| heading.as_ref().map(|(l, t)| (*l, slug::github_slug(t))))
                .unwrap_or((0, String::new()));
            (
                Contract::new(LANGUAGE, format!("h{level} #{anchor}")),
                parse::first_paragraph(&sv.body, true, DOC_CAP),
            )
        }
        Some(PartKind::Preamble) | None => (
            Contract::new(LANGUAGE, "preamble"),
            parse::first_paragraph(&sv.body, false, DOC_CAP),
        ),
    }
}
