//! `create_symbol` handler: top-level declarations, child members inside an enclosing symbol
//! (`parent_id` / `within`), and Rust `impl` block disambiguation (#320).

use crate::{SgpServer, ToolRequest, slug, str_param, tx_param, write_file};
use sace_engine::commit::{SymbolPlacement, placement_ranks};
use sace_engine::{LanguageAdapter, ObjectStore, ParsedSymbol, TxHandle};
use sace_model::{Contract, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Live symbols belonging to `cid` at `tx.base + tx.writes`.
fn live_container_members(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    cid: &str,
) -> Result<BTreeMap<SymbolId, SymbolVersion>, String> {
    let mut out = BTreeMap::new();
    for sv in store
        .container_members_in_snapshot(&tx.base_snapshot_id, cid)
        .map_err(|e| e.to_string())?
    {
        if sv.alive && !tx.writes.contains_key(&sv.symbol_id) {
            out.insert(sv.symbol_id.clone(), sv);
        }
    }
    for (sid, sv) in &tx.writes {
        if sv.container_id == cid && sv.alive {
            out.insert(sid.clone(), sv.clone());
        }
    }
    Ok(out)
}

/// Resolve optional `parent_id`, target `container_id`, and container language for `create_symbol`.
fn resolve_create_target(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    params: &Value,
) -> Result<(Option<SymbolVersion>, String, String), String> {
    let parent = if let Some(pid) = str_param(params, "parent_id") {
        let sv = match tx.writes.get(pid).cloned() {
            Some(staged) => Some(staged),
            None => store
                .get_symbol_in_snapshot(&tx.base_snapshot_id, pid)
                .map_err(|e| e.to_string())?,
        };
        let Some(sv) = sv.filter(|s| s.alive) else {
            return Err(format!(
                "create_symbol: parent symbol `{pid}` not found or not alive"
            ));
        };
        if SgpServer::staged_container(store, tx, &sv.container_id)?.is_none() {
            return Err(format!("container not found: {}", sv.container_id));
        }
        Some(sv)
    } else {
        None
    };
    let cid = if let Some(parent) = &parent {
        if str_param(params, "container_id").is_some() || str_param(params, "path").is_some() {
            let explicit = SgpServer::resolve_container_param(store, tx, params)?;
            if explicit != parent.container_id {
                return Err(format!(
                    "create_symbol: parent `{}` belongs to container `{}`, not `{explicit}`",
                    parent.symbol_id, parent.container_id
                ));
            }
        }
        parent.container_id.clone()
    } else {
        SgpServer::resolve_container_param(store, tx, params)?
    };
    let language = SgpServer::staged_container(store, tx, &cid)?
        .map_or_else(|| adapter.language().to_string(), |c| c.language);
    if let Some(parent) = &parent
        && language == "rust"
        && parent.kind != "impl"
    {
        return Err(format!(
            "create_symbol: parent `{}` has kind `{}` (in Rust, only `impl` blocks can host child symbols; target an `impl_<Type>` symbol instead)",
            parent.symbol_id, parent.kind
        ));
    }
    Ok((parent, cid, language))
}

/// Parse one newly created declaration (or Rust `impl` member when `parent` is set), attaching
/// structured `multi_item_body` details when the body contains multiple items.
fn parse_created_body(
    adapter: &dyn LanguageAdapter,
    language: &str,
    parent: Option<&SymbolVersion>,
    body: &str,
    failure_detail: &mut Option<Value>,
) -> Result<ParsedSymbol, String> {
    let (label, result) = if parent.is_some() && language == "rust" {
        (
            "impl member",
            Ok(sace_adapter_rs::parse_impl_member_symbol(body)),
        )
    } else {
        (
            "declaration",
            adapter.parse_symbol_in_language(language, body),
        )
    };
    match result {
        Ok(p) if !p.ok => {
            let detail = p.syntax_error.as_ref().map_or_else(String::new, |e| {
                format!(" (line {}: {})", e.line, e.message)
            });
            if let Some(err) = p.syntax_error.as_ref()
                && err.message.contains("must contain exactly one")
            {
                *failure_detail = Some(json!({
                    "code": "multi_item_body",
                    "fix_hint": SgpServer::multi_item_fix_hint(&err.message),
                }));
            }
            Err(format!(
                "create_symbol: body is not one parseable {label}{detail}"
            ))
        }
        Ok(p) => Ok(p),
        Err(_) => Ok(ParsedSymbol::default()),
    }
}

/// Disambiguate multiple Rust `impl` blocks in the same container with `#1`, `#2`, ... (matching
/// `sace-adapter-rs`'s importer naming) so distinct inherent / trait impl blocks coexist without
/// false scope collisions (#320).
fn disambiguate_rust_impl_name(
    live_members: &BTreeMap<SymbolId, SymbolVersion>,
    base_name: String,
) -> (String, bool) {
    let existing: BTreeSet<&str> = live_members
        .values()
        .filter(|sv| sv.parent_id.is_none() && sv.namespace == "impl")
        .map(|sv| sv.display_name.as_str())
        .collect();
    if !existing.contains(base_name.as_str()) {
        return (base_name, false);
    }
    let mut n = 1usize;
    loop {
        let candidate = format!("{base_name}#{n}");
        if !existing.contains(candidate.as_str()) {
            return (candidate, true);
        }
        n += 1;
    }
}

/// Plain (non-slot) `order_rank` for a newly created child under `parent_id`.
fn next_plain_child_rank(live_members: &BTreeMap<SymbolId, SymbolVersion>, parent_id: &str) -> u64 {
    live_members
        .values()
        .filter(|sv| {
            sv.parent_id.as_deref() == Some(parent_id) && !sace_host::is_slot_rank(sv.order_rank)
        })
        .map(|sv| sv.order_rank.saturating_add(1))
        .max()
        .unwrap_or(0)
}

/// Validate placement anchors for a child symbol so we never mutate a slot-ranked sibling's rank.
fn check_child_placement(
    placement: &Result<SymbolPlacement, String>,
    live_members: &BTreeMap<SymbolId, SymbolVersion>,
    parent_id: &str,
    language: &str,
) -> Result<(), String> {
    let Ok(SymbolPlacement::Before(anchor) | SymbolPlacement::After(anchor)) = placement else {
        return Ok(());
    };
    let Some(anchor_sv) = live_members.get(anchor) else {
        return Err(format!(
            "create_symbol: placement anchor `{anchor}` is not a live child of `{parent_id}`"
        ));
    };
    if anchor_sv.parent_id.as_deref() != Some(parent_id) {
        return Err(format!(
            "create_symbol: placement anchor `{anchor}` is not a live child of `{parent_id}`"
        ));
    }
    if language == "rust" && sace_host::is_slot_rank(anchor_sv.order_rank) {
        return Err(
            "create_symbol: before_symbol_id/after_symbol_id cannot target an imported slot-ranked impl member; omit placement to append cleanly before `}`".into(),
        );
    }
    Ok(())
}

/// Choose a deterministic `symbol_id` for a newly created symbol.
#[expect(
    clippy::too_many_arguments,
    reason = "cohesive id-selection inputs from create_symbol"
)]
fn choose_symbol_id(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    params: &Value,
    cid: &str,
    parent: Option<&SymbolVersion>,
    body: &str,
    display_name: &str,
    namespace: &str,
    disambiguated: bool,
    explicit_scope: bool,
    taken: &impl Fn(&str) -> bool,
) -> Result<String, String> {
    if let Some(sid) = str_param(params, "symbol_id") {
        return Ok(sid.to_string());
    }
    let parent_key = parent.map_or("", |p| p.symbol_id.as_str());
    let fallback_id = || {
        let h = sace_model::sha256_hex(
            format!(
                "create_symbol\0{}\0{}\0{}\0{cid}\0{parent_key}\0{namespace}\0{display_name}",
                tx.agent_id, tx.tx_id, tx.base_commit
            )
            .as_bytes(),
        );
        format!("sym_{}_{}", slug(display_name), &h[..12])
    };
    if let Some(parent) = parent {
        if !explicit_scope {
            let dslug = sace_adapter_rs::sanitize_slug(&display_name.replace('#', "_"));
            let candidate = format!("{}__{dslug}", parent.symbol_id);
            if !taken(&candidate) {
                return Ok(candidate);
            }
        }
        return Ok(fallback_id());
    }
    if disambiguated {
        let path = SgpServer::staged_container(store, tx, cid)?
            .map(|c| c.path_meta)
            .unwrap_or_default();
        if !path.is_empty() {
            let stem = path.strip_suffix(".rs").unwrap_or(&path);
            let fslug = sace_adapter_rs::sanitize_slug(stem);
            let dslug = sace_adapter_rs::sanitize_slug(&display_name.replace('#', "_"));
            let candidate = format!("sym_{fslug}__{dslug}");
            if !taken(&candidate) {
                return Ok(candidate);
            }
        }
        return Ok(fallback_id());
    }
    if explicit_scope {
        return Ok(fallback_id());
    }
    let path = SgpServer::staged_container(store, tx, cid)?
        .map(|c| c.path_meta)
        .unwrap_or_default();
    let parsed_meta = Some((body, display_name, namespace));
    Ok(SgpServer::importer_ids(adapter, &path, parsed_meta)
        .and_then(|(_, sid)| sid)
        .filter(|sid| !taken(sid))
        .unwrap_or_else(fallback_id))
}

/// Derive authored metadata using the same container context as the importer and overlay it onto
/// `sv` while preserving explicit caller parent and plain non-slot child ranks.
#[expect(
    clippy::too_many_arguments,
    reason = "cohesive importer-context overlay inputs from create_symbol"
)]
fn apply_imported_creation(
    adapter: &dyn LanguageAdapter,
    mut overlay: sace_model::Snapshot,
    placement: &SymbolPlacement,
    params: &Value,
    sv: &mut SymbolVersion,
    explicit_parent: bool,
    explicit_scope: bool,
    taken: &impl Fn(&str) -> bool,
) -> Option<u64> {
    let cid = &sv.container_id;
    let container = overlay.containers.get_mut(cid)?;
    let path = container.path_meta.clone();
    if overlay.symbols.contains_key(&sv.symbol_id) {
        return None;
    }
    let mut probe = sv.clone();
    let positioned = match placement {
        SymbolPlacement::End => None,
        SymbolPlacement::Before(anchor) => Some((anchor, false)),
        SymbolPlacement::After(anchor) => Some((anchor, true)),
    };
    if let Some((anchor, after)) = positioned {
        let members = container
            .members
            .iter()
            .filter_map(|id| overlay.symbols.get(id))
            .filter(|s| s.alive)
            .map(|s| (s.symbol_id.clone(), s.clone()))
            .collect();
        let (rank, bumped) = placement_ranks(&members, cid, anchor, after).ok()?;
        probe.order_rank = rank;
        for member in bumped {
            overlay.symbols.insert(member.symbol_id.clone(), member);
        }
    }
    let id = probe.symbol_id.clone();
    container.members.push(id.clone());
    overlay.symbols.insert(id.clone(), probe.clone());
    container.members.sort_by(|a, b| {
        (overlay.symbols[a].order_rank, a).cmp(&(overlay.symbols[b].order_rank, b))
    });
    let projected = adapter.project_container(&overlay, cid).ok()?;
    for rel in projected.files.keys() {
        sace_engine::validate_container_path(rel).ok()?;
    }
    let parsed_snap = write_file::parse_file(adapter, &projected.files, &path).ok()?;
    let mut matches = parsed_snap.symbols.values().filter(|candidate| {
        candidate.language == probe.language
            // Importers can suffix duplicate names to represent existing source.
            // A create must keep the parsed name so the scope guard can reject it.
            && candidate.display_name == probe.display_name
            && candidate.parent_id.is_some() == probe.parent_id.is_some()
            && candidate.body == probe.body
            && (candidate.symbol_id == id || !overlay.symbols.contains_key(&candidate.symbol_id))
    });
    let imported = matches.next()?.clone();
    if matches.next().is_some() {
        return None;
    }
    if !explicit_scope && str_param(params, "symbol_id").is_none() && !taken(&imported.symbol_id) {
        sv.symbol_id = imported.symbol_id;
    }
    if str_param(params, "display_name").is_none() {
        sv.display_name = imported.display_name;
    }
    if str_param(params, "kind").is_none() {
        sv.kind = imported.kind;
    }
    if str_param(params, "namespace").is_none() {
        sv.namespace = imported.namespace;
    }
    if str_param(params, "visibility").is_none() {
        sv.visibility = imported.visibility;
    }
    let canonical_rank = if explicit_parent {
        None
    } else {
        if imported.order_rank >= sv.order_rank {
            sv.order_rank = imported.order_rank;
        }
        sv.parent_id = imported.parent_id;
        Some(imported.order_rank)
    };
    sv.doc = imported.doc;
    sv.contract = imported.contract;
    canonical_rank
}

impl SgpServer {
    fn build_created_symbol(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        params: &Value,
        placement: &Result<SymbolPlacement, String>,
        failure_detail: &mut Option<Value>,
    ) -> Result<(SymbolVersion, Option<Contract>, Option<u64>), String> {
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let (parent, cid, language) = resolve_create_target(store, adapter, tx, params)?;
        let raw_body = str_param(params, "body").unwrap_or_default().to_string();
        let body = if parent.is_some() && language == "rust" {
            sace_adapter_rs::normalize_impl_member_body(&raw_body)
        } else {
            raw_body
        };
        let parsed =
            parse_created_body(adapter, &language, parent.as_ref(), &body, failure_detail)?;
        let pick = |key: &str, parsed_v: Option<String>, default: &str| {
            str_param(params, key)
                .map(ToString::to_string)
                .or(parsed_v)
                .unwrap_or_else(|| default.to_string())
        };
        let display_name = pick("display_name", parsed.display_name.clone(), "");
        if display_name.is_empty() {
            return Err(
                "create_symbol: display_name is required (adapter could not infer it)".into(),
            );
        }
        let kind = pick("kind", parsed.kind.clone(), "symbol");
        let namespace = pick("namespace", parsed.namespace.clone(), "value");
        let visibility = pick("visibility", parsed.visibility.clone(), "exported");
        let rust_impl = parent.is_none()
            && language == "rust"
            && kind == "impl"
            && namespace == "impl"
            && str_param(params, "display_name").is_none();
        let live_members = if parent.is_some() || rust_impl {
            live_container_members(store, tx, &cid)?
        } else {
            BTreeMap::new()
        };
        let (display_name, disambiguated) = if rust_impl {
            disambiguate_rust_impl_name(&live_members, display_name)
        } else {
            (display_name, false)
        };
        if let Some(parent) = &parent {
            check_child_placement(placement, &live_members, &parent.symbol_id, &language)?;
        }
        let explicit_scope =
            str_param(params, "display_name").is_some() || str_param(params, "namespace").is_some();
        let taken = |sid: &str| {
            tx.writes.contains_key(sid)
                || store
                    .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                    .ok()
                    .flatten()
                    .is_some()
        };
        let symbol_id = choose_symbol_id(
            store,
            adapter,
            tx,
            params,
            &cid,
            parent.as_ref(),
            &body,
            &display_name,
            &namespace,
            disambiguated,
            explicit_scope,
            &taken,
        )?;
        let contract = parsed
            .contract
            .clone()
            .unwrap_or_else(|| Contract::new(language.clone(), body.clone()));
        let contract_override = str_param(params, "contract_surface")
            .map(|surface| Contract::new(language.clone(), surface));
        let order_rank = if let Some(parent) = &parent {
            next_plain_child_rank(&live_members, &parent.symbol_id)
        } else {
            self.commit_engine
                .next_order_rank(store, tx_id, &cid)
                .map_err(|e| e.to_string())?
        };
        let mut sv = SymbolVersion {
            symbol_id,
            alive: true,
            language,
            kind,
            display_name,
            namespace,
            container_id: cid,
            parent_id: parent.as_ref().map(|p| p.symbol_id.clone()),
            visibility,
            body,
            doc: parsed.doc.clone().unwrap_or_default(),
            contract,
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
        let canonical_rank = placement.as_ref().ok().and_then(|placement| {
            let overlay = self
                .commit_engine
                .tx_overlay_closure(store, tx_id, &BTreeSet::from([sv.container_id.clone()]))
                .ok()?;
            apply_imported_creation(
                adapter,
                overlay,
                placement,
                params,
                &mut sv,
                parent.is_some(),
                explicit_scope,
                &taken,
            )
        });
        sv.rehash();
        Ok((sv, contract_override, canonical_rank))
    }

    /// Stage a new symbol via `create_symbol`, supporting both top-level declarations and child
    /// members inside an existing enclosing symbol (`parent_id`), plus disambiguation of multiple
    /// Rust `impl` blocks in the same module (#320).
    pub fn handle_create_symbol(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        include_refs: bool,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        let tx_id = tx_param(&req.params);
        let placement = SymbolPlacement::from_anchors(
            str_param(&req.params, "before_symbol_id"),
            str_param(&req.params, "after_symbol_id"),
        )
        .map_err(|e| e.to_string());
        let (sv, contract_override, canonical_rank) = self.build_created_symbol(
            store,
            adapter,
            tx_id,
            &req.params,
            &placement,
            failure_detail,
        )?;
        let sid = sv.symbol_id.clone();
        let mut meta = json!({
            "symbol_id": sid,
            "display_name": sv.display_name,
            "kind": sv.kind,
            "namespace": sv.namespace,
            "visibility": sv.visibility,
            "container_id": sv.container_id,
            "order_rank": sv.order_rank,
        });
        if let Some(pid) = &sv.parent_id {
            meta["parent_id"] = json!(pid);
        }
        let placement = placement?;
        let diags = self
            .commit_engine
            .stage_create_symbol_with_order(
                store,
                adapter,
                tx_id,
                sv,
                contract_override,
                (&placement, canonical_rank),
            )
            .map_err(|e| Self::policy_tool_error(failure_detail, &e))?;
        let mut out = Self::staged_result(&self.commit_engine, tx_id, &sid, &diags, include_refs);
        let staged_rank = self
            .commit_engine
            .active_tx(tx_id)
            .and_then(|tx| tx.writes.get(&sid))
            .map(|sv| sv.order_rank);
        if let (Value::Object(o), Value::Object(m)) = (&mut out, meta) {
            o.extend(m);
            if let Some(rank) = staged_rank {
                o.insert("order_rank".into(), json!(rank));
            }
        }
        Ok(out)
    }
}
