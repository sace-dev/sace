mod analysis;
mod diff;

pub(crate) use analysis::analyze_snapshots;
pub(crate) use diff::symbol_diff_lines;

use sace_engine::ObjectStore;
use sace_model::{Commit, Snapshot, SymbolVersion};
use sace_store_sqlite::SqliteStore;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Review-priority taxonomy of one changed symbol: variant order is the review order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChangeCategory {
    /// A publicly exported symbol whose surface, existence or `pub` visibility changed.
    PublicApi,
    /// A non-public symbol whose existing signature or contract changed.
    InternalContract,
    /// A move, file relocation, rename or scope move without a material body change.
    Move,
    /// UI, CSS, HTML, JSX / TSX, SFC or dashboard view code.
    Ui,
    /// A real implementation change.
    Logic,
    /// Test code.
    Test,
    /// Imports, doc- or comment-only edits and `order_rank`-only reorders.
    Chore,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct CommitImpactSummary {
    pub contracts_changed: usize,
    pub callers_impacted: usize,
    pub symbols_added: usize,
    pub symbols_modified: usize,
    pub symbols_removed: usize,
    pub public_api_changed: usize,
    pub internal_contracts_changed: usize,
    pub callers_adapted: usize,
    pub callers_unchanged: usize,
    pub moves_pure: usize,
    pub moves_edited: usize,
    pub ui_changed: usize,
    pub logic_changed: usize,
    pub tests_changed: usize,
    pub chores_changed: usize,
}

/// Impact metadata merged onto one `diff["symbols"]` / `diff["changes"]` row.
#[derive(Debug, Serialize)]
pub(crate) struct SymbolImpactMeta {
    pub category: ChangeCategory,
    pub visibility: String,
    /// Set only when both versions exist and the signature changed.
    pub old_signature: Option<String>,
    pub new_signature: Option<String>,
    pub callers: Vec<String>,
    pub caller_count: usize,
    pub adapted_callers: Vec<AdaptedCaller>,
    pub unchanged_callers: Vec<CallerRef>,
    pub move_info: Option<MoveInfo>,
    pub diff_lines: Vec<DiffLine>,
    /// Row identity for a metadata-only change that `diff_refs` leaves out.
    #[serde(skip)]
    pub entry: Option<EntryHint>,
}

pub(crate) fn classify_symbol(input: &ClassifyInput<'_>) -> ChangeCategory {
    if is_import(input.kind, input.display_name) {
        return ChangeCategory::Chore;
    }
    if input.pure_move {
        return ChangeCategory::Move;
    }
    if is_test(input.display_name, input.path) {
        return ChangeCategory::Test;
    }
    let api_changed = match (input.old_public, input.new_public) {
        (Some(old), Some(new)) => (old || new) && (old != new || input.contract_changed),
        (Some(public), None) | (None, Some(public)) => public,
        (None, None) => false,
    };
    let both_exist = input.old_public.is_some() && input.new_public.is_some();
    if api_changed {
        ChangeCategory::PublicApi
    } else if both_exist && input.contract_changed {
        ChangeCategory::InternalContract
    } else if input.chore_only {
        ChangeCategory::Chore
    } else if is_ui(input.display_name, input.path) {
        ChangeCategory::Ui
    } else {
        ChangeCategory::Logic
    }
}

/// Analyze one commit against its first parent (an empty snapshot for a root commit).
pub(crate) fn analyze_commit_impact(
    store: &SqliteStore,
    commit: &Commit,
    changed_symbol_ids: &[String],
) -> CommitImpact {
    if changed_symbol_ids.is_empty() {
        return CommitImpact::default();
    }
    let Ok(current) = store.get_snapshot(&commit.snapshot_id) else {
        return CommitImpact::default();
    };
    let previous = if let Some(parent_id) = commit.parents.first() {
        let Ok(snapshot) = store
            .get_commit(parent_id)
            .and_then(|parent| store.get_snapshot(&parent.snapshot_id))
        else {
            return CommitImpact::default();
        };
        snapshot
    } else {
        Snapshot::default()
    };
    analyze_snapshots(&previous, &current, changed_symbol_ids)
}

/// How a symbol travelled in a commit (`move_info.kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MoveKind {
    PureMove,
    MovedEdited,
    FileRelocated,
    SymbolRenamed,
    ScopeMoved,
    ExtractedHelper,
    InlinedHelper,
    Reordered,
}

impl MoveKind {
    /// The symbol itself travelled (not a helper extraction or a reorder).
    const fn relocates(self) -> bool {
        matches!(
            self,
            Self::PureMove
                | Self::MovedEdited
                | Self::FileRelocated
                | Self::SymbolRenamed
                | Self::ScopeMoved
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DiffLineKind {
    Ctx,
    Del,
    Add,
    Gap,
}

/// One line of a SACE-native body diff; `highlights` are `[start, end)` char offsets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
    pub highlights: Vec<[usize; 2]>,
}

impl DiffLine {
    fn new(kind: DiffLineKind, text: &str) -> Self {
        Self {
            kind,
            text: text.to_owned(),
            highlights: Vec::new(),
        }
    }

    fn gap(count: usize, what: &str) -> Self {
        let plural = if count == 1 { "" } else { "s" };
        Self {
            kind: DiffLineKind::Gap,
            text: format!("⋯ {count} {what} line{plural} ⋯"),
            highlights: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CallerRef {
    pub symbol_id: String,
    pub name: String,
    pub path: String,
}

/// A caller modified in the same commit, with a compact diff of how its call site adapted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct AdaptedCaller {
    pub symbol_id: String,
    pub name: String,
    pub path: String,
    pub diff_lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct MoveInfo {
    pub kind: MoveKind,
    pub from_path: String,
    pub to_path: String,
    pub old_name: String,
    pub new_name: String,
    pub old_parent: Option<String>,
    pub new_parent: Option<String>,
    pub old_visibility: String,
    pub new_visibility: String,
    pub body_changed: bool,
    pub related_symbol_id: Option<String>,
    pub related_symbol_name: Option<String>,
    pub lines_delta: i64,
}

/// Row fields of a change whose body and contract are unchanged (`diff_refs` omits it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EntryHint {
    pub name: String,
    pub kind: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct SplitTarget {
    pub to_path: String,
    pub symbol_count: usize,
    pub pure_count: usize,
    pub edited_count: usize,
}

/// One file whose symbols moved out to two or more files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FileSplit {
    pub from_path: String,
    pub targets: Vec<SplitTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct MergeSource {
    pub from_path: String,
    pub symbol_count: usize,
    pub file_removed: bool,
}

/// One file that received moved symbols from two or more files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FileMerge {
    pub to_path: String,
    pub sources: Vec<MergeSource>,
    pub pure_count: usize,
    pub edited_count: usize,
}

/// Every live symbol of `from_path` moved to `to_path` and `from_path` is now empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct FileRelocation {
    pub from_path: String,
    pub to_path: String,
    pub symbol_count: usize,
    pub body_edits: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct RenameRecord {
    pub symbol_id: String,
    pub old_name: String,
    pub new_name: String,
    pub path: String,
    pub adapted_caller_count: usize,
}

/// A helper extracted out of (or inlined into) a caller modified in the same commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ExtractionRecord {
    pub from_symbol: String,
    pub to_symbol: String,
    pub from_symbol_id: String,
    pub to_symbol_id: String,
    pub kind: MoveKind,
    pub path: String,
    pub net_lines: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ScopeMoveRecord {
    pub symbol_id: String,
    pub name: String,
    pub path: String,
    pub old_parent: Option<String>,
    pub new_parent: Option<String>,
    pub old_visibility: String,
    pub new_visibility: String,
}

/// Commit-level refactor overview (`diff["refactors"]`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct RefactorSummary {
    pub file_splits: Vec<FileSplit>,
    pub file_merges: Vec<FileMerge>,
    pub file_relocations: Vec<FileRelocation>,
    pub renames: Vec<RenameRecord>,
    pub extractions: Vec<ExtractionRecord>,
    pub scope_moves: Vec<ScopeMoveRecord>,
    pub pure_move_count: usize,
    pub reordered_count: usize,
}

/// Everything the Diff Inspector needs about one commit.
#[derive(Debug, Default)]
pub(crate) struct CommitImpact {
    pub summary: CommitImpactSummary,
    pub symbols: BTreeMap<String, SymbolImpactMeta>,
    pub refactors: RefactorSummary,
}

impl SymbolImpactMeta {
    /// Best-effort metadata for a diff row the commit analysis could not resolve.
    pub(crate) fn fallback(
        name: &str,
        kind: &str,
        path: &str,
        status: &str,
        contract_changed: bool,
    ) -> Self {
        let side = |absent_when: &str| (status != absent_when).then_some(false);
        let category = classify_symbol(&ClassifyInput {
            display_name: name,
            kind,
            path,
            old_public: side("created"),
            new_public: side("deleted"),
            contract_changed,
            ..ClassifyInput::default()
        });
        Self {
            category,
            visibility: visibility_label(""),
            old_signature: None,
            new_signature: None,
            callers: Vec::new(),
            caller_count: 0,
            adapted_callers: Vec::new(),
            unchanged_callers: Vec::new(),
            move_info: None,
            diff_lines: Vec::new(),
            entry: None,
        }
    }
}

/// Classification facts about one changed symbol.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClassifyInput<'a> {
    pub display_name: &'a str,
    pub kind: &'a str,
    pub path: &'a str,
    /// Whether the old version is publicly exported (`None`: no old version).
    pub old_public: Option<bool>,
    /// Whether the new version is publicly exported (`None`: no new version).
    pub new_public: Option<bool>,
    /// The signature / contract changed beyond a rename or a visibility edit.
    pub contract_changed: bool,
    /// A move, rename or scope move without a material body or exported-surface change.
    pub pure_move: bool,
    /// Only comments, docs, whitespace or `order_rank` changed.
    pub chore_only: bool,
}

fn is_import(kind: &str, display_name: &str) -> bool {
    let kind = kind.to_ascii_lowercase();
    kind.contains("import")
        || kind
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .any(|word| word == "use")
        || ["use ", "import ", "import{", "import("]
            .iter()
            .any(|prefix| display_name.starts_with(prefix))
        || matches!(display_name, "import" | "imports")
}

fn is_test(display_name: &str, path: &str) -> bool {
    ["tests/", "_test.", ".test.", ".spec."]
        .iter()
        .any(|marker| path.contains(marker))
        || display_name.starts_with("test_")
        || display_name == "tests"
}

fn is_ui(display_name: &str, path: &str) -> bool {
    let ui_extension = std::path::Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| {
            ["css", "scss", "html", "htm", "tsx", "jsx", "vue", "svelte"]
                .iter()
                .any(|ui| extension.eq_ignore_ascii_case(ui))
        });
    ui_extension
        || path.contains("ui_v3/")
        || ["_css.rs", "_html.rs", "_js.rs"]
            .iter()
            .any(|suffix| path.ends_with(suffix))
        || ["render", "CSS", "HTML"]
            .iter()
            .any(|prefix| display_name.starts_with(prefix))
}

/// Whether a symbol is publicly exported: an explicit `pub` / `export` visibility, else a
/// `pub` / `export` keyword leading its contract surface.
pub(crate) fn is_public(visibility: &str, surface: &str) -> bool {
    let visibility = visibility.trim();
    if matches!(visibility, "pub" | "public" | "export" | "exported") {
        return true;
    }
    if visibility.starts_with("pub(")
        || matches!(
            visibility,
            "private" | "crate" | "internal" | "protected" | "local" | "module" | "package"
        )
    {
        return false;
    }
    surface_is_public(surface)
}

fn surface_is_public(surface: &str) -> bool {
    let mut rest = surface.trim_start();
    loop {
        if rest.starts_with("#[") {
            let mut depth = 0_usize;
            let mut end = None;
            for (index, ch) in rest.char_indices() {
                if ch == '[' {
                    depth += 1;
                } else if ch == ']' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(index + 1);
                        break;
                    }
                }
            }
            let Some(end) = end else {
                return false;
            };
            rest = rest.get(end..).unwrap_or_default().trim_start();
        } else if rest.starts_with("//") {
            rest = rest
                .split_once('\n')
                .map_or("", |(_, tail)| tail)
                .trim_start();
        } else {
            break;
        }
    }
    ["pub ", "export "]
        .iter()
        .any(|keyword| rest.starts_with(keyword))
}

fn visibility_label(visibility: &str) -> String {
    let visibility = visibility.trim();
    if visibility.is_empty() {
        "private".to_owned()
    } else {
        visibility.to_owned()
    }
}

fn public_symbol(symbol: &SymbolVersion) -> bool {
    is_public(&symbol.visibility, &symbol.contract.surface)
}

/// `old` and `new` are equal once `old_name` is renamed to `new_name`.
fn rename_equivalent(old: &str, new: &str, old_name: &str, new_name: &str) -> bool {
    old == new
        || (!old_name.is_empty() && old_name != new_name && old.replace(old_name, new_name) == new)
}

fn is_comment_line(line: &str) -> bool {
    ["//", "/*", "*/", "* ", "# ", "<!--", "-- "]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        || matches!(line, "*" | "#")
}

/// Trimmed, non-blank, non-comment lines: what a body computes, ignoring docs and layout.
fn code_lines(body: &str) -> Vec<&str> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !is_comment_line(line))
        .collect()
}

/// The bodies compute the same thing modulo a rename, comments, docs and whitespace.
fn material_body_same(old: &SymbolVersion, new: &SymbolVersion) -> bool {
    let renamed: std::borrow::Cow<'_, str> =
        if old.display_name.is_empty() || old.display_name == new.display_name {
            std::borrow::Cow::Borrowed(old.body.as_str())
        } else {
            std::borrow::Cow::Owned(old.body.replace(&old.display_name, &new.display_name))
        };
    code_lines(&renamed) == code_lines(&new.body)
}

/// Contract surfaces match modulo a rename, the visibility keyword and whitespace.
fn surface_equivalent(old: &SymbolVersion, new: &SymbolVersion) -> bool {
    normalized_surface(old, &new.display_name) == normalized_surface(new, &new.display_name)
}

fn normalized_surface(symbol: &SymbolVersion, target_name: &str) -> String {
    let mut surface = symbol.contract.surface.clone();
    if !symbol.display_name.is_empty() && symbol.display_name != target_name {
        surface = surface.replace(&symbol.display_name, target_name);
    }
    let visibility = symbol.visibility.trim();
    if !visibility.is_empty() && visibility != "private" {
        surface = surface.replacen(visibility, "", 1);
    }
    surface.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At least half of the distinct code lines are shared (Jaccard >= 0.5).
fn similar_bodies(old: &str, new: &str) -> bool {
    let old_lines: BTreeSet<&str> = code_lines(old).into_iter().collect();
    let new_lines: BTreeSet<&str> = code_lines(new).into_iter().collect();
    let shared = old_lines.intersection(&new_lines).count();
    let total = old_lines.union(&new_lines).count();
    total > 0 && shared * 2 >= total
}

fn line_count(body: &str) -> usize {
    body.lines().count()
}

fn signed_delta(old: usize, new: usize) -> i64 {
    let magnitude = i64::try_from(old.abs_diff(new)).unwrap_or(i64::MAX);
    if new >= old { magnitude } else { -magnitude }
}

#[cfg(test)]
mod tests;
