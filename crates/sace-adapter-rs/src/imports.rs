//! Group-preserving Rust `use` import merging for `update_container_imports`.
//!
//! Classifies `use` statements into standard-library (`std` / `core` / `alloc`), external crate,
//! and local (`crate` / `super` / `self`) groups via `syn`, inserting newly added `use` items
//! into their matching group while preserving existing group ordering, blank-line separators,
//! inner attributes, slot-encoded imports, and container line endings.

use crate::project::{
    import_slots, is_inner_entry, slot_eligible, split_import_gap, trailing_imports,
};
use sace_model::SymbolVersion;
use syn::UseTree;

/// Rust import group bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportGroup {
    Std,
    External,
    Local,
}

/// Group ordering convention inferred from existing `use` statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupOrder {
    /// `std`/`core`/`alloc`, then external crates, then `crate`/`super`/`self`.
    StdExternalLocal,
    /// External crates, then `crate`/`super`/`self`, then `std`/`core`/`alloc`.
    ExternalLocalStd,
    /// `crate`/`super`/`self`, then external crates, then `std`/`core`/`alloc`.
    LocalExternalStd,
}

impl GroupOrder {
    const fn rank(self, group: ImportGroup) -> u8 {
        match (self, group) {
            (Self::StdExternalLocal, ImportGroup::Std)
            | (Self::ExternalLocalStd, ImportGroup::External)
            | (Self::LocalExternalStd, ImportGroup::Local) => 0,
            (Self::StdExternalLocal | Self::LocalExternalStd, ImportGroup::External)
            | (Self::ExternalLocalStd, ImportGroup::Local) => 1,
            (Self::StdExternalLocal, ImportGroup::Local)
            | (Self::ExternalLocalStd | Self::LocalExternalStd, ImportGroup::Std) => 2,
        }
    }
}

/// Apply `remove` and `add` edits to a Rust container's `external_imports` while preserving
/// inner attributes, slot-encoded imports, group ordering, blank-line gaps, and line endings.
#[must_use]
pub fn merge_rust_imports(
    current: &[String],
    members: &[SymbolVersion],
    remove: &[String],
    add: &[String],
) -> Vec<String> {
    // @sace-calls partition_entries
    // @sace-calls apply_removals
    // @sace-calls normalize_eol
    // @sace-calls already_present
    // @sace-calls classify_use
    // @sace-calls insert_use
    let crlf = current.iter().any(|entry| entry.contains("\r\n"))
        || members.iter().any(|sv| sv.body.contains("\r\n"));
    let nl = if crlf { "\r\n" } else { "\n" };
    let blank_gap = if crlf { "\r\n\r\n" } else { "\n\n" };

    let (mut inners, mut slots, mut header) = partition_entries(current, members);
    apply_removals(&mut inners, &mut slots, &mut header, remove);

    for raw in add {
        let normalized = normalize_eol(raw, nl);
        let clean = normalized.trim_end();
        if clean.trim().is_empty() || already_present(&inners, &slots, &header, clean) {
            continue;
        }
        if is_inner_entry(clean) {
            inners.push(clean.to_owned());
        } else if let Some((group, sort_key)) = classify_use(clean) {
            insert_use(&mut header, clean, group, &sort_key, blank_gap);
        } else {
            header.push(clean.to_owned());
        }
    }

    let mut out = Vec::with_capacity(inners.len() + slots.len() + header.len());
    out.extend(inners);
    out.extend(slots);
    out.extend(header);
    out
}

/// Partition `current` into `(inners, slots, header)` using the same slot-demand rules as
/// [`crate::project`].
fn partition_entries(
    current: &[String],
    members: &[SymbolVersion],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let roots: Vec<&SymbolVersion> = members
        .iter()
        .filter(|sv| sv.alive && sv.parent_id.is_none())
        .collect();
    let last = roots
        .iter()
        .map(|sv| sv.order_rank)
        .filter(|rank| !sace_host::is_slot_rank(*rank))
        .max()
        .unwrap_or(0);
    let before = roots
        .iter()
        .map(|sv| import_slots(sv.order_rank))
        .max()
        .unwrap_or(0);
    let demand = before + trailing_imports(last);
    let eligible_count = current.iter().filter(|e| slot_eligible(e)).count() as u64;
    let mut slots_left = demand.min(eligible_count);

    let mut inners = Vec::new();
    let mut slots = Vec::new();
    let mut header = Vec::new();
    for entry in current {
        if is_inner_entry(entry) {
            inners.push(entry.clone());
        } else if slots_left > 0 && slot_eligible(entry) {
            slots.push(entry.clone());
            slots_left -= 1;
        } else {
            header.push(entry.clone());
        }
    }
    (inners, slots, header)
}

/// Remove entries matching `remove` (CRLF/LF- and whitespace-normalized), carrying any leading
/// blank-line gap from a removed group head onto its next surviving sibling.
fn apply_removals(
    inners: &mut Vec<String>,
    slots: &mut Vec<String>,
    header: &mut Vec<String>,
    remove: &[String],
) {
    // @sace-calls normalize_lf_trimmed
    // @sace-calls classify_use
    if remove.is_empty() {
        return;
    }
    let matches_remove = |entry: &str| {
        let (_, source) = split_import_gap(entry);
        let norm_entry = normalize_lf_trimmed(source);
        remove
            .iter()
            .any(|candidate| normalize_lf_trimmed(candidate) == norm_entry)
    };
    inners.retain(|entry| !matches_remove(entry));
    slots.retain(|entry| !matches_remove(entry));

    let mut kept: Vec<String> = Vec::with_capacity(header.len());
    let mut carry_gap: Option<String> = None;
    for entry in header.drain(..) {
        let (gap, source) = split_import_gap(&entry);
        if matches_remove(&entry) {
            if carry_gap.is_none()
                && let Some(leading) = gap
            {
                carry_gap = Some(leading.to_owned());
            }
            continue;
        }
        if let Some(carried) = carry_gap.take() {
            if gap.is_none() && !kept.is_empty() && classify_use(source).is_some() {
                kept.push(format!("{carried}{source}"));
            } else {
                kept.push(entry);
            }
        } else {
            kept.push(entry);
        }
    }
    if let Some(first) = kept.first_mut()
        && let (Some(_), source) = split_import_gap(first)
    {
        *first = source.to_owned();
    }
    *header = kept;
}

fn already_present(inners: &[String], slots: &[String], header: &[String], clean: &str) -> bool {
    // @sace-calls normalize_lf_trimmed
    let target = normalize_lf_trimmed(clean);
    inners
        .iter()
        .chain(slots.iter())
        .chain(header.iter())
        .any(|existing| normalize_lf_trimmed(split_import_gap(existing).1) == target)
}

fn normalize_lf_trimmed(text: &str) -> String {
    text.replace("\r\n", "\n").trim().to_owned()
}

fn normalize_eol(text: &str, nl: &str) -> String {
    let lf = text.replace("\r\n", "\n");
    if nl == "\r\n" {
        lf.replace('\n', "\r\n")
    } else {
        lf
    }
}

/// Parse one header entry as a Rust `use` item and return `(ImportGroup, sort_key)`.
fn classify_use(entry: &str) -> Option<(ImportGroup, String)> {
    // @sace-calls first_path_segment
    // @sace-calls use_tree_key
    let (_, source) = split_import_gap(entry);
    let item = syn::parse_str::<syn::ItemUse>(source.trim()).ok()?;
    let root = first_path_segment(&item.tree)?;
    let group = match root.as_str() {
        "std" | "core" | "alloc" => ImportGroup::Std,
        "crate" | "super" | "self" => ImportGroup::Local,
        _ => ImportGroup::External,
    };
    Some((group, use_tree_key(&item.tree)))
}

fn first_path_segment(tree: &UseTree) -> Option<String> {
    match tree {
        UseTree::Path(path) => Some(path.ident.to_string()),
        UseTree::Name(name) => Some(name.ident.to_string()),
        UseTree::Rename(rename) => Some(rename.ident.to_string()),
        UseTree::Group(group) => group.items.first().and_then(first_path_segment),
        UseTree::Glob(_) => None,
    }
}

fn use_tree_key(tree: &UseTree) -> String {
    match tree {
        UseTree::Path(path) => format!("{}::{}", path.ident, use_tree_key(&path.tree)),
        UseTree::Name(name) => name.ident.to_string(),
        UseTree::Rename(rename) => format!("{} as {}", rename.ident, rename.rename),
        UseTree::Glob(_) => "*".to_owned(),
        UseTree::Group(group) => {
            let parts: Vec<String> = group.items.iter().map(use_tree_key).collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// Insert a classified `use` item into `header` in its matching group, preserving existing group
/// ordering, alphabetical order inside sorted groups, and blank-line group separators.
fn insert_use(
    header: &mut Vec<String>,
    clean: &str,
    group: ImportGroup,
    sort_key: &str,
    blank_gap: &str,
) {
    // @sace-calls classify_use
    // @sace-calls group_run
    // @sace-calls infer_group_order
    // @sace-calls rank
    let classified: Vec<(usize, ImportGroup, String)> = header
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| classify_use(entry).map(|(g, key)| (i, g, key)))
        .collect();
    let Some(&(first_use_idx, _, _)) = classified.first() else {
        header.push(clean.to_owned());
        return;
    };

    if let Some((run_start, run_end)) = group_run(&classified, group) {
        let keys: Vec<&str> = classified[run_start..=run_end]
            .iter()
            .map(|(_, _, key)| key.as_str())
            .collect();
        let sorted = keys.windows(2).all(|pair| pair[0] <= pair[1]);
        let target_offset = if sorted {
            keys.iter()
                .position(|key| sort_key < *key)
                .unwrap_or(keys.len())
        } else {
            keys.len()
        };
        let head_header_idx = classified[run_start].0;
        if target_offset == 0 {
            let carried = split_import_gap(&header[head_header_idx])
                .0
                .map(str::to_owned);
            if let Some(gap) = carried {
                let source = split_import_gap(&header[head_header_idx]).1.to_owned();
                header[head_header_idx] = source;
                header.insert(head_header_idx, format!("{gap}{clean}"));
            } else {
                header.insert(head_header_idx, clean.to_owned());
            }
        } else {
            let insert_idx = classified[run_start + target_offset - 1].0 + 1;
            header.insert(insert_idx, clean.to_owned());
        }
        return;
    }

    let order = infer_group_order(&classified);
    let has_blank_gaps = header
        .iter()
        .enumerate()
        .any(|(i, entry)| i > 0 && split_import_gap(entry).0.is_some());
    let target_rank = order.rank(group);
    if let Some(&(next_idx, _, _)) = classified
        .iter()
        .find(|(_, g, _)| order.rank(*g) > target_rank)
    {
        if next_idx == first_use_idx {
            header.insert(next_idx, clean.to_owned());
            if has_blank_gaps && split_import_gap(&header[next_idx + 1]).0.is_none() {
                header[next_idx + 1] = format!("{blank_gap}{}", header[next_idx + 1]);
            }
        } else if has_blank_gaps {
            header.insert(next_idx, format!("{blank_gap}{clean}"));
            if split_import_gap(&header[next_idx + 1]).0.is_none() {
                header[next_idx + 1] = format!("{blank_gap}{}", header[next_idx + 1]);
            }
        } else {
            header.insert(next_idx, clean.to_owned());
        }
    } else {
        let insert_idx = classified
            .last()
            .map_or(header.len(), |(idx, _, _)| idx + 1);
        let entry = if has_blank_gaps {
            format!("{blank_gap}{clean}")
        } else {
            clean.to_owned()
        };
        header.insert(insert_idx, entry);
    }
}

fn group_run(
    classified: &[(usize, ImportGroup, String)],
    group: ImportGroup,
) -> Option<(usize, usize)> {
    let start = classified.iter().position(|(_, g, _)| *g == group)?;
    let mut end = start;
    while end + 1 < classified.len() && classified[end + 1].1 == group {
        end += 1;
    }
    Some((start, end))
}

fn infer_group_order(classified: &[(usize, ImportGroup, String)]) -> GroupOrder {
    let pos = |target| classified.iter().position(|(_, g, _)| *g == target);
    let std_pos = pos(ImportGroup::Std);
    let ext_pos = pos(ImportGroup::External);
    let local_pos = pos(ImportGroup::Local);
    if let Some(s) = std_pos
        && (ext_pos.is_some_and(|e| e < s) || local_pos.is_some_and(|l| l < s))
    {
        if let (Some(e), Some(l)) = (ext_pos, local_pos)
            && e < l
        {
            return GroupOrder::ExternalLocalStd;
        }
        return GroupOrder::LocalExternalStd;
    }
    if std_pos.is_none()
        && let (Some(e), Some(l)) = (ext_pos, local_pos)
        && l < e
    {
        return GroupOrder::LocalExternalStd;
    }
    GroupOrder::StdExternalLocal
}

#[cfg(test)]
mod tests {
    use super::merge_rust_imports;
    use crate::import::build_snapshot;
    use crate::project::project;

    fn merge(src: &str, remove: &[&str], add: &[&str]) -> String {
        let mut snap = build_snapshot(&[("src/lib.rs".to_owned(), src.to_owned())]);
        let members: Vec<_> = snap.symbols.values().cloned().collect();
        let ctr = snap.containers.get_mut("ctr_src_lib").expect("container");
        let rm: Vec<String> = remove.iter().map(|s| (*s).to_owned()).collect();
        let ad: Vec<String> = add.iter().map(|s| (*s).to_owned()).collect();
        ctr.external_imports = merge_rust_imports(&ctr.external_imports, &members, &rm, &ad);
        project(&snap, "ctr_src_lib").expect("project").text
    }

    #[test]
    fn inserts_std_external_and_local_into_matching_groups() {
        let src = "use std::fmt;\n\nuse serde::Serialize;\n\nuse crate::model;\n\npub fn f() {}\n";
        let got = merge(
            src,
            &[],
            &[
                "use std::collections::BTreeMap;",
                "use std::io;",
                "use anyhow::Result;",
                "use tokio::runtime;",
                "use crate::alpha;",
                "use super::zeta;",
            ],
        );
        let want = "use std::collections::BTreeMap;\nuse std::fmt;\nuse std::io;\n\n\
            use anyhow::Result;\nuse serde::Serialize;\nuse tokio::runtime;\n\n\
            use crate::alpha;\nuse crate::model;\nuse super::zeta;\n\npub fn f() {}\n";
        assert_eq!(got, want);
    }

    #[test]
    fn creates_missing_middle_group_with_blank_line_separation() {
        let src = "use std::fmt;\n\nuse crate::model;\n\npub fn f() {}\n";
        let got = merge(src, &[], &["use serde::Serialize;"]);
        assert_eq!(
            got,
            "use std::fmt;\n\nuse serde::Serialize;\n\nuse crate::model;\n\npub fn f() {}\n"
        );
    }

    #[test]
    fn preserves_reverse_project_group_order_and_slot_imports() {
        let src = "use crate::model;\nuse serde::Serialize;\nuse std::fmt;\n\npub fn f() {}\n";
        let got = merge(
            src,
            &[],
            &["use std::io;", "use anyhow::Result;", "use crate::alpha;"],
        );
        assert_eq!(
            got,
            "use crate::alpha;\nuse crate::model;\nuse anyhow::Result;\nuse serde::Serialize;\nuse std::fmt;\nuse std::io;\n\npub fn f() {}\n"
        );
        let slotted = "//! Root.\n\npub mod a;\n\npub use a::Thing;\n\npub fn f() {}\n";
        let got_slot = merge(slotted, &[], &["use std::io;"]);
        assert!(
            got_slot.find("use std::io;").expect("io") < got_slot.find("pub mod a;").expect("mod")
        );
        assert!(
            got_slot.find("pub mod a;").expect("mod")
                < got_slot.find("pub use a::Thing;").expect("use")
        );
    }

    #[test]
    fn removing_group_head_preserves_blank_line_and_crlf_projection_keeps_crlf() {
        let src = "use std::fmt;\r\n\r\nuse anyhow::Result;\r\nuse serde::Serialize;\r\n\r\npub fn f() {\r\n    let x = 1;\r\n}\r\n";
        let got = merge(
            src,
            &["use anyhow::Result;"],
            &["use tokio::{\n    io,\n    sync,\n};"],
        );
        assert_eq!(
            got,
            "use std::fmt;\r\n\r\nuse serde::Serialize;\r\nuse tokio::{\r\n    io,\r\n    sync,\r\n};\r\n\r\npub fn f() {\r\n    let x = 1;\r\n}\r\n"
        );
    }
}
