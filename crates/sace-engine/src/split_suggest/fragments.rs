//! Language-agnostic fragment classification and import-to-cluster association for `split_suggest`.

use super::SplitCluster;
use crate::policy::TestClassifier;
use sace_model::{EdgeKind, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashCommentMode {
    SpaceOnly,
    NonDirective,
}

#[derive(Debug, PartialEq, Eq)]
enum ImportToken<'a> {
    Ident(&'a str),
    Dot,
    ColonColon,
    Other,
}

pub(super) struct RootPartition<'a> {
    pub(super) imports: BTreeSet<&'a str>,
    pub(super) fragments: BTreeSet<&'a str>,
    pub(super) tests: BTreeSet<&'a str>,
    pub(super) prod: BTreeSet<&'a str>,
}

fn scan_to_eol(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(|&b| b != b'\n') {
        i += 1;
    }
    i
}

fn scan_past_bytes(bytes: &[u8], mut i: usize, needle: &[u8]) -> usize {
    while let Some(slice) = bytes.get(i..i + needle.len()) {
        if slice == needle {
            return i + needle.len();
        }
        i += 1;
    }
    bytes.len()
}

fn skip_comment_at(
    bytes: &[u8],
    start: usize,
    hash_mode: HashCommentMode,
    allow_markup_and_dash: bool,
) -> Option<usize> {
    let rest = bytes.get(start..)?;
    if rest.starts_with(b"//") {
        return Some(scan_to_eol(bytes, start + 2));
    }
    if rest.starts_with(b"/*") {
        return Some(scan_past_bytes(bytes, start + 2, b"*/"));
    }
    if allow_markup_and_dash && rest.starts_with(b"<!--") {
        return Some(scan_past_bytes(bytes, start + 4, b"-->"));
    }
    if allow_markup_and_dash
        && rest.starts_with(b"--")
        && rest
            .get(2)
            .is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'-'))
    {
        return Some(scan_to_eol(bytes, start + 2));
    }
    if rest.starts_with(b"#") {
        let ok = match hash_mode {
            HashCommentMode::SpaceOnly => rest.get(1).is_some_and(|&b| b == b' ' || b == b'\t'),
            HashCommentMode::NonDirective => rest
                .get(1)
                .is_none_or(|b| !matches!(b, b'[' | b'!') && !b.is_ascii_alphabetic()),
        };
        if ok {
            return Some(scan_to_eol(bytes, start + 1));
        }
    }
    None
}

fn is_comment_only_body(body: &str) -> bool {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(ch) = body.get(i..).and_then(|s| s.chars().next())
            && ch.is_whitespace()
        {
            i += ch.len_utf8();
        } else if let Some(next) = skip_comment_at(bytes, i, HashCommentMode::NonDirective, true) {
            i = next;
        } else {
            return false;
        }
    }
    true
}

fn is_import_group(members: &[&SymbolVersion]) -> bool {
    !members.is_empty()
        && members.iter().all(|sv| {
            matches!(sv.kind.as_str(), "import" | "imports" | "import_group")
                || sv.display_name.starts_with("__import")
        })
}

fn is_semantic_declaration_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function"
            | "async_function"
            | "method"
            | "async_method"
            | "constructor"
            | "class"
            | "struct"
            | "enum"
            | "enum_variant"
            | "union"
            | "interface"
            | "trait"
            | "trait_alias"
            | "impl"
            | "type"
            | "type_alias"
            | "const"
            | "constant"
            | "static"
            | "let"
            | "var"
            | "variable"
            | "field"
            | "property"
            | "module"
            | "mod"
            | "namespace"
            | "package"
            | "macro"
            | "macro_call"
            | "foreign_mod"
            | "default_export"
            | "cjs_export"
            | "reexport"
            | "test"
            | "component"
            | "service"
            | "message"
            | "rpc"
            | "resource"
            | "data"
            | "table"
            | "view"
            | "query"
            | "mutation"
            | "subscription"
            | "operation"
            | "rule"
            | "block"
    )
}

fn is_non_code_fragment_group(
    members: &[&SymbolVersion],
    has_dependents: bool,
    has_outgoing_edges: bool,
) -> bool {
    !members.is_empty()
        && members.iter().all(|sv| {
            let explicit_fragment = matches!(
                sv.kind.as_str(),
                "trivia"
                    | "comment"
                    | "whitespace"
                    | "blank"
                    | "preamble"
                    | "header"
                    | "layout"
                    | "fragment"
            ) || sv.namespace == "layout";
            if explicit_fragment || sv.body.trim().is_empty() || is_comment_only_body(&sv.body) {
                return true;
            }
            let synthetic = sv.display_name.trim().is_empty() || sv.display_name.starts_with("__");
            synthetic
                && !is_semantic_declaration_kind(&sv.kind)
                && !has_dependents
                && !has_outgoing_edges
        })
}

pub(super) fn partition_container_roots<'a>(
    group_members: &BTreeMap<&'a str, Vec<&'a SymbolVersion>>,
    root_of: &BTreeMap<&'a str, &'a str>,
    intra_edges: &BTreeSet<(&'a str, &'a str)>,
    external_callers_by_sym: &BTreeMap<&str, BTreeSet<&str>>,
    path: &str,
    test_classifier: TestClassifier,
    include_fragments: bool,
) -> RootPartition<'a> {
    let mut part = RootPartition {
        imports: BTreeSet::new(),
        fragments: BTreeSet::new(),
        tests: BTreeSet::new(),
        prod: BTreeSet::new(),
    };
    if include_fragments {
        for (&root, members) in group_members {
            if members.iter().any(|sv| test_classifier(sv, path)) {
                part.tests.insert(root);
            } else {
                part.prod.insert(root);
            }
        }
        return part;
    }

    let mut has_dependents: BTreeSet<&'a str> = BTreeSet::new();
    let mut has_outgoing: BTreeSet<&'a str> = BTreeSet::new();
    for (&root, members) in group_members {
        if members.iter().any(|sv| {
            external_callers_by_sym
                .get(sv.symbol_id.as_str())
                .is_some_and(|c| !c.is_empty())
        }) {
            has_dependents.insert(root);
        }
    }
    for &(src_id, dst_id) in intra_edges {
        if let (Some(&sr), Some(&dr)) = (root_of.get(src_id), root_of.get(dst_id))
            && sr != dr
        {
            has_outgoing.insert(sr);
            has_dependents.insert(dr);
        }
    }

    for (&root, members) in group_members {
        if is_import_group(members) {
            part.imports.insert(root);
        } else if is_non_code_fragment_group(
            members,
            has_dependents.contains(root),
            has_outgoing.contains(root),
        ) {
            part.fragments.insert(root);
        } else if members.iter().any(|sv| test_classifier(sv, path)) {
            part.tests.insert(root);
        } else {
            part.prod.insert(root);
        }
    }
    part
}

fn collect_code_identifiers<'a>(body: &'a str, out: &mut BTreeSet<&'a str>) {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if let Some(next) = skip_comment_at(bytes, i, HashCommentMode::SpaceOnly, false) {
            i = next;
        } else if b.is_ascii_alphabetic() || matches!(b, b'_' | b'$') {
            let start = i;
            i += 1;
            while bytes
                .get(i)
                .is_some_and(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$'))
            {
                i += 1;
            }
            if let Some(ident) = body.get(start..i)
                && ident != "_"
            {
                out.insert(ident);
            }
        } else {
            i += 1;
        }
    }
}

fn is_import_clause_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "import"
            | "from"
            | "as"
            | "type"
            | "typeof"
            | "default"
            | "export"
            | "require"
            | "use"
            | "pub"
            | "crate"
            | "self"
            | "super"
            | "static"
            | "public"
            | "using"
            | "package"
            | "mod"
            | "with"
            | "assert"
            | "const"
            | "let"
            | "var"
            | "extern"
            | "include"
            | "open"
    )
}

fn tokenize_import_body(body: &str) -> Vec<ImportToken<'_>> {
    let bytes = body.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b.is_ascii_whitespace() {
            i += 1;
        } else if let Some(next) = skip_comment_at(bytes, i, HashCommentMode::NonDirective, false) {
            i = next;
        } else if matches!(b, b'\'' | b'"' | b'`') {
            i += 1;
            while let Some(&c) = bytes.get(i) {
                if c == b'\\' {
                    i = i.saturating_add(2).min(bytes.len());
                    continue;
                }
                i += 1;
                if c == b {
                    break;
                }
            }
            tokens.push(ImportToken::Other);
        } else if bytes.get(i..).is_some_and(|r| r.starts_with(b"::")) {
            tokens.push(ImportToken::ColonColon);
            i += 2;
        } else if b == b'.' {
            tokens.push(ImportToken::Dot);
            i += 1;
        } else if b.is_ascii_alphabetic() || matches!(b, b'_' | b'$') {
            let start = i;
            i += 1;
            while bytes
                .get(i)
                .is_some_and(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$'))
            {
                i += 1;
            }
            if let Some(ident) = body.get(start..i) {
                tokens.push(ImportToken::Ident(ident));
            }
        } else {
            tokens.push(ImportToken::Other);
            i += 1;
        }
    }
    tokens
}

/// Extract language-agnostic imported identifier tokens from an import symbol's body.
fn extract_import_identifiers(sv: &SymbolVersion) -> BTreeSet<&str> {
    let tokens = tokenize_import_body(&sv.body);
    let start_idx = if matches!(tokens.first(), Some(ImportToken::Ident("from"))) {
        tokens
            .iter()
            .position(|tok| *tok == ImportToken::Ident("import"))
            .map_or(0, |pos| pos + 1)
    } else {
        0
    };
    let slice = tokens.get(start_idx..).unwrap_or(&[]);

    let mut out: BTreeSet<&str> = BTreeSet::new();
    let mut idx = 0usize;
    while let Some(tok) = slice.get(idx) {
        if let ImportToken::Ident(ident) = *tok {
            if slice.get(idx + 1) == Some(&ImportToken::Ident("as"))
                && let Some(ImportToken::Ident(alias)) = slice.get(idx + 2)
            {
                if *alias != "_" {
                    out.insert(*alias);
                }
                idx += 3;
                continue;
            }
            if matches!(
                slice.get(idx + 1),
                Some(ImportToken::Dot | ImportToken::ColonColon)
            ) {
                idx += 1;
                continue;
            }
            if ident != "_" && !is_import_clause_keyword(ident) {
                out.insert(ident);
            }
        }
        idx += 1;
    }

    if out.is_empty()
        && !sv.display_name.is_empty()
        && !sv.display_name.starts_with("__")
        && sv
            .display_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
        && !is_import_clause_keyword(&sv.display_name)
    {
        out.insert(sv.display_name.as_str());
    }
    out
}

fn index_cluster_for_imports<'a>(
    idx: usize,
    cluster: &'a SplitCluster,
    container_syms: &BTreeMap<&'a str, &'a SymbolVersion>,
    sym_to_cluster: &mut BTreeMap<&'a str, usize>,
    cluster_ext_targets: &mut [BTreeSet<&'a str>],
    cluster_idents: &mut [BTreeSet<&'a str>],
) {
    for sid in &cluster.symbol_ids {
        let Some((&sym_key, &sv)) = container_syms.get_key_value(sid.as_str()) else {
            continue;
        };
        sym_to_cluster.insert(sym_key, idx);
        if let Some(ext_targets) = cluster_ext_targets.get_mut(idx) {
            for edge in &sv.refs {
                if edge.kind != EdgeKind::Unresolved
                    && !container_syms.contains_key(edge.to.as_str())
                {
                    ext_targets.insert(edge.to.as_str());
                }
            }
        }
        if let Some(idents) = cluster_idents.get_mut(idx) {
            collect_code_identifiers(&sv.body, idents);
        }
    }
}

/// Associate suppressed import roots with either one cluster (`associated_imports`) or
/// `shared_imports` (when used by 2+ clusters or not attributable to any single cluster).
pub(super) fn associate_imports(
    import_roots: &BTreeSet<&str>,
    group_members: &BTreeMap<&str, Vec<&SymbolVersion>>,
    root_of: &BTreeMap<&str, &str>,
    container_syms: &BTreeMap<&str, &SymbolVersion>,
    intra_edges: &BTreeSet<(&str, &str)>,
    test_cluster: Option<&mut SplitCluster>,
    clusters: &mut [SplitCluster],
) -> Vec<SymbolId> {
    let total_clusters = clusters.len() + usize::from(test_cluster.is_some());
    let mut sym_to_cluster: BTreeMap<&str, usize> = BTreeMap::new();
    let mut cluster_ext_targets: Vec<BTreeSet<&str>> = vec![BTreeSet::new(); total_clusters];
    let mut cluster_idents: Vec<BTreeSet<&str>> = vec![BTreeSet::new(); total_clusters];

    for (idx, cluster) in clusters.iter().enumerate() {
        index_cluster_for_imports(
            idx,
            cluster,
            container_syms,
            &mut sym_to_cluster,
            &mut cluster_ext_targets,
            &mut cluster_idents,
        );
    }
    if let Some(tc) = test_cluster.as_deref() {
        index_cluster_for_imports(
            clusters.len(),
            tc,
            container_syms,
            &mut sym_to_cluster,
            &mut cluster_ext_targets,
            &mut cluster_idents,
        );
    }

    let mut direct_refs: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
    for &(src_id, dst_id) in intra_edges {
        if let (Some(&c), Some(&dr)) = (sym_to_cluster.get(src_id), root_of.get(dst_id))
            && import_roots.contains(dr)
        {
            direct_refs.entry(dr).or_default().insert(c);
        }
        if let (Some(&c), Some(&sr)) = (sym_to_cluster.get(dst_id), root_of.get(src_id))
            && import_roots.contains(sr)
        {
            direct_refs.entry(sr).or_default().insert(c);
        }
    }

    let mut per_cluster_imports: Vec<BTreeSet<SymbolId>> = vec![BTreeSet::new(); total_clusters];
    let mut shared_imports: BTreeSet<SymbolId> = BTreeSet::new();
    for &imp_root in import_roots {
        let Some(imp_members) = group_members.get(imp_root) else {
            continue;
        };
        let mut refs = direct_refs.get(imp_root).cloned().unwrap_or_default();
        if refs.is_empty() && total_clusters > 0 {
            let mut imp_targets: BTreeSet<&str> = BTreeSet::new();
            let mut imp_idents: BTreeSet<&str> = BTreeSet::new();
            for sv in imp_members {
                for edge in &sv.refs {
                    if edge.kind != EdgeKind::Unresolved
                        && !container_syms.contains_key(edge.to.as_str())
                    {
                        imp_targets.insert(edge.to.as_str());
                    }
                }
                imp_idents.extend(extract_import_identifiers(sv));
            }
            for c in 0..total_clusters {
                let by_target = !imp_targets.is_empty()
                    && cluster_ext_targets
                        .get(c)
                        .is_some_and(|t| !t.is_disjoint(&imp_targets));
                let by_ident = !imp_idents.is_empty()
                    && cluster_idents
                        .get(c)
                        .is_some_and(|i| !i.is_disjoint(&imp_idents));
                if by_target || by_ident {
                    refs.insert(c);
                }
            }
        }
        if refs.len() == 1
            && let Some(&only) = refs.iter().next()
            && let Some(bucket) = per_cluster_imports.get_mut(only)
        {
            bucket.extend(imp_members.iter().map(|sv| sv.symbol_id.clone()));
        } else {
            shared_imports.extend(imp_members.iter().map(|sv| sv.symbol_id.clone()));
        }
    }

    for (idx, cluster) in clusters.iter_mut().enumerate() {
        if let Some(imports) = per_cluster_imports.get_mut(idx) {
            cluster.associated_imports = std::mem::take(imports).into_iter().collect();
        }
    }
    if let Some(tc) = test_cluster
        && let Some(imports) = per_cluster_imports.get_mut(clusters.len())
    {
        tc.associated_imports = std::mem::take(imports).into_iter().collect();
    }
    shared_imports.into_iter().collect()
}
