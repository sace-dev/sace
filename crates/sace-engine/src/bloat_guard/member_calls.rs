//! Language-agnostic `EdgeKind::UnresolvedMemberCall` orphan suppression helpers for `bloat_guard`.

use super::detectors::container_path;
use crate::adapter::LanguageAdapter;
use crate::store::ObjectStore;
use sace_model::{EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn has_unresolved_member_caller(
    (store, after, adapter): (
        Option<&dyn ObjectStore>,
        &Snapshot,
        Option<&dyn LanguageAdapter>,
    ),
    (sid, sv, target_path): (&str, &SymbolVersion, &str),
    member_callers_after: &BTreeMap<&str, Vec<MemberCallSite<'_>>>,
    file_cache: &mut BTreeMap<String, Option<String>>,
) -> bool {
    if sv.kind != "method" && !sv.display_name.contains('.') {
        return false;
    }
    let Some(method) = sv
        .display_name
        .rsplit('.')
        .next()
        .filter(|name| !name.is_empty())
    else {
        return false;
    };
    let arity_range = parse_member_arity_range(&sv.contract.surface);
    let arity_ok = |call_arity: Option<usize>| match (arity_range, call_arity) {
        (Some((min, max)), Some(arity)) => arity >= min && arity <= max,
        _ => true,
    };
    if let Some(local) = member_callers_after.get(method) {
        for site in local {
            if site.caller_sid == sid || !arity_ok(site.arity) {
                continue;
            }
            let caller_path = container_path(after, site.container_id);
            let scope_ok = adapter.is_none_or(|a| {
                a.unresolved_member_call_scope_compatible(
                    &sv.language,
                    target_path,
                    caller_path,
                    &mut |p| read_snapshot_file(store, after, adapter, p, file_cache),
                )
            });
            if scope_ok {
                return true;
            }
        }
    }
    let Some(s) = store.filter(|_| !after.snapshot_id.is_empty()) else {
        return false;
    };
    let (min_a, max_a) = match arity_range {
        Some((min, max)) => (
            min,
            if max == usize::MAX {
                min.saturating_add(16)
            } else {
                max.min(min.saturating_add(32))
            },
        ),
        None => (0, 16),
    };
    let mut ids = BTreeSet::new();
    for arity in min_a..=max_a {
        if let Ok(found) =
            s.reverse_callers_in_snapshot(&after.snapshot_id, &format!("{method}/{arity}"))
        {
            ids.extend(found);
        }
    }
    if let Ok(found) = s.reverse_callers_in_snapshot(&after.snapshot_id, method) {
        ids.extend(found);
    }
    ids.retain(|cid| cid != sid && !after.symbols.contains_key(cid));
    let Ok(syms) = s.get_symbols_in_snapshot(&after.snapshot_id, &ids) else {
        return false;
    };
    let missing_cids: BTreeSet<String> = syms
        .values()
        .filter(|c| c.alive && !after.containers.contains_key(&c.container_id))
        .map(|c| c.container_id.clone())
        .collect();
    let extra_ctrs = if missing_cids.is_empty() {
        BTreeMap::new()
    } else {
        s.get_containers_in_snapshot(&after.snapshot_id, &missing_cids)
            .unwrap_or_default()
    };
    for caller in syms.values() {
        if !caller.alive {
            continue;
        }
        let matches = caller.refs.iter().any(|e| {
            e.kind == EdgeKind::UnresolvedMemberCall
                && e.decode_unresolved_member_call()
                    .is_some_and(|(m, a)| m == method && arity_ok(a))
        });
        if !matches {
            continue;
        }
        let caller_path = after
            .containers
            .get(&caller.container_id)
            .or_else(|| extra_ctrs.get(&caller.container_id))
            .map_or("", |c| c.path_meta.as_str());
        let scope_ok = adapter.is_none_or(|a| {
            a.unresolved_member_call_scope_compatible(
                &sv.language,
                target_path,
                caller_path,
                &mut |p| read_snapshot_file(store, after, adapter, p, file_cache),
            )
        });
        if scope_ok {
            return true;
        }
    }
    false
}

fn parse_member_arity_range(surface: &str) -> Option<(usize, usize)> {
    let bytes = surface.as_bytes();
    let mut i = 0;
    let mut lt = 0usize;
    let mut start = None;
    while let Some(&b) = bytes.get(i) {
        if b == b'=' && bytes.get(i + 1) == Some(&b'>') {
            i += 2;
            continue;
        }
        match b {
            b'<' => lt += 1,
            b'>' if lt > 0 => lt -= 1,
            b'(' if lt == 0 => {
                start = Some(i + 1);
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let start = start?;
    let (mut paren, mut bracket, mut brace, mut angle) = (1usize, 0usize, 0usize, 0usize);
    let mut pos = start;
    let mut seg_start = start;
    let mut params = Vec::new();
    while let Some(&b) = bytes.get(pos) {
        if b == b'=' && bytes.get(pos + 1) == Some(&b'>') {
            pos += 2;
            continue;
        }
        match b {
            b'(' => paren += 1,
            b')' => {
                paren -= 1;
                if paren == 0 {
                    params.push(&surface[seg_start..pos]);
                    break;
                }
            }
            b'[' => bracket += 1,
            b']' if bracket > 0 => bracket -= 1,
            b'{' => brace += 1,
            b'}' if brace > 0 => brace -= 1,
            b'<' => angle += 1,
            b'>' if angle > 0 => angle -= 1,
            b',' if paren == 1 && bracket == 0 && brace == 0 && angle == 0 => {
                params.push(&surface[seg_start..pos]);
                seg_start = pos + 1;
            }
            _ => {}
        }
        pos += 1;
    }
    if paren != 0 {
        return None;
    }
    let (mut min_a, mut max_a) = (0usize, 0usize);
    for raw in params {
        let p = raw.trim();
        if p.is_empty() {
            continue;
        }
        if p.starts_with("...") {
            max_a = usize::MAX;
            continue;
        }
        let optional = p.contains('=')
            || p.split(':')
                .next()
                .is_some_and(|lhs| lhs.trim_end().ends_with('?'));
        if optional {
            max_a = max_a.saturating_add(1);
        } else {
            min_a += 1;
            max_a = max_a.saturating_add(1);
        }
    }
    Some((min_a, max_a))
}

fn read_snapshot_file(
    store: Option<&dyn ObjectStore>,
    after: &Snapshot,
    adapter: Option<&dyn LanguageAdapter>,
    rel_path: &str,
    cache: &mut BTreeMap<String, Option<String>>,
) -> Option<String> {
    if let Some(hit) = cache.get(rel_path) {
        return hit.clone();
    }
    let render = |ctr: &sace_model::Container, members: &[SymbolVersion]| -> String {
        if let Some(a) = adapter {
            let mut mini = Snapshot::default();
            let mut updated = ctr.clone();
            updated.members = members.iter().map(|sv| sv.symbol_id.clone()).collect();
            mini.containers.insert(ctr.container_id.clone(), updated);
            for sv in members {
                mini.symbols.insert(sv.symbol_id.clone(), sv.clone());
            }
            if let Ok(proj) = a.project_container(&mini, &ctr.container_id)
                && let Some(text) = proj.files.get(&ctr.path_meta)
            {
                return text.clone();
            }
        }
        members
            .iter()
            .map(|sv| sv.body.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let text = if let Some(ctr) = after.containers.values().find(|c| c.path_meta == rel_path) {
        let missing: BTreeSet<String> = ctr
            .members
            .iter()
            .filter(|id| !after.symbols.contains_key(*id))
            .cloned()
            .collect();
        let base_syms = if !missing.is_empty() && !after.snapshot_id.is_empty() {
            store
                .and_then(|s| s.get_symbols_in_snapshot(&after.snapshot_id, &missing).ok())
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        let mut members: Vec<SymbolVersion> = ctr
            .members
            .iter()
            .filter_map(|sid| {
                after
                    .symbols
                    .get(sid)
                    .or_else(|| base_syms.get(sid))
                    .cloned()
            })
            .filter(|sv| sv.alive)
            .collect();
        members.sort_by_key(|sv| sv.order_rank);
        Some(render(ctr, &members))
    } else if let Some(s) = store.filter(|_| !after.snapshot_id.is_empty())
        && let Ok(Some(cid)) = s.find_container_by_path_in_snapshot(&after.snapshot_id, rel_path)
        && let Ok(ctrs) =
            s.get_containers_in_snapshot(&after.snapshot_id, &BTreeSet::from([cid.clone()]))
        && let Some(ctr) = ctrs.get(&cid)
        && let Ok(mut members) = s.container_members_in_snapshot(&after.snapshot_id, &cid)
    {
        members.retain(|sv| sv.alive);
        members.sort_by_key(|sv| sv.order_rank);
        Some(render(ctr, &members))
    } else {
        None
    };
    cache.insert(rel_path.to_owned(), text.clone());
    text
}

#[derive(Clone, Copy)]
pub(super) struct MemberCallSite<'a> {
    pub(super) caller_sid: &'a str,
    pub(super) arity: Option<usize>,
    pub(super) container_id: &'a str,
}
