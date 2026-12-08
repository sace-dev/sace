//! Source-addressed TypeScript resolution inputs. Unchanged source bodies never enter the
//! reconciliation process. The cache holds the original parser facts, so both a failed
//! import that becomes resolvable and a changed type alias participate in normal linking.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sace_engine::{
    IncrementalSemanticsPublication, IndexedImport, IndexedImportResult, IndexedImportSemantics,
    PinnedSourceLookup,
};
use sace_host::{
    SourceAliases, WorkspaceDiscovery, parallel_try_map_with_limit, with_source_aliases,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};

use super::Index;
use super::files::ResolutionInputs;
use super::prepared::{PreparedModule, analyze_prepared};
use super::semantic::Module;
use super::semantic::interfaces::TypeHierarchy;
use crate::{LANGUAGE, project};

mod invalidation;

use invalidation::{RelinkScope, relink_scope};

const FACTS_SCHEMA: &str = "typescript/1";
const RESOLVER_STATE: &str = "";
const SOURCE_BATCH: usize = 64;
const LINK_BATCH: usize = 64;
const LINK_WORKER_BYTES: u64 = 128 * 1024 * 1024;
const MAX_LINK_WORKERS: usize = 8;

type Linked = BTreeMap<SymbolId, BTreeSet<DependencyEdge>>;
type Cached = BTreeMap<String, CachedModule>;

#[derive(Serialize, Deserialize)]
struct ResolverState {
    aliases_hash: String,
    hierarchy: TypeHierarchy,
    #[serde(default)]
    inputs: Option<ResolutionInputs>,
    #[serde(default)]
    hierarchy_inputs: Option<BTreeSet<String>>,
}

struct LinkObservation {
    hierarchy: TypeHierarchy,
    inputs: ResolutionInputs,
    hierarchy_inputs: Option<BTreeSet<String>>,
    routes_changed: BTreeSet<String>,
    replayed_locally: bool,
    replay_files: usize,
}

#[derive(Serialize, Deserialize)]
struct CachedModule {
    container: ContainerId,
    members: Vec<Member>,
    owners: BTreeSet<SymbolId>,
    #[serde(with = "arc_module")]
    syntax: Arc<Module>,
    linked: Linked,
    #[serde(default)]
    imports: BTreeSet<String>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Member {
    id: SymbolId,
    kind: String,
    name: String,
    parent: Option<SymbolId>,
    private: bool,
    is_static: bool,
}

impl Member {
    fn from_symbol(symbol: SymbolVersion) -> Self {
        Self {
            id: symbol.symbol_id,
            kind: symbol.kind,
            name: symbol.display_name,
            parent: symbol.parent_id,
            private: symbol.visibility == "private",
            is_static: symbol.contract.surface.starts_with("method static "),
        }
    }

    // Only structural fields consumed by the resolver are restored. No stub is ever published,
    // used as compiler input, or returned as a graph write.
    fn shape(&self, container: &str) -> SymbolVersion {
        SymbolVersion {
            symbol_id: self.id.clone(),
            alive: true,
            language: LANGUAGE.into(),
            kind: self.kind.clone(),
            display_name: self.name.clone(),
            namespace: String::new(),
            container_id: container.to_owned(),
            parent_id: self.parent.clone(),
            visibility: if self.private {
                "private".into()
            } else {
                String::new()
            },
            body: String::new(),
            doc: String::new(),
            contract: Contract {
                contract_hash: String::new(),
                language: String::new(),
                surface: if self.is_static {
                    "method static ".into()
                } else {
                    String::new()
                },
            },
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        }
    }
}

fn analyze(path: &str, text: &str) -> Result<Option<CachedModule>, String> {
    let Some(source_type) = project::source_type(path) else {
        return Ok(None);
    };
    let file = project::build_file_with_map(path, text, source_type);
    let syntax = analyze_prepared(
        path,
        text,
        file.maps,
        file.import_uses,
        file.fatal_error,
        file.has_statements,
        file.has_children,
    )?
    .module;
    let owners = file
        .symbols
        .iter()
        .filter(|symbol| {
            syntax.uses.contains_key(&symbol.symbol_id)
                || syntax
                    .unresolved_member_calls
                    .contains_key(&symbol.symbol_id)
                || matches!(symbol.kind.as_str(), "class" | "method")
        })
        .map(|symbol| symbol.symbol_id.clone())
        .collect();
    let members = file
        .symbols
        .into_iter()
        .filter(|symbol| {
            symbol.parent_id.is_some()
                || matches!(
                    symbol.kind.as_str(),
                    "class" | "interface" | "type" | "const" | "let" | "var"
                )
        })
        .map(Member::from_symbol)
        .collect();
    Ok(Some(CachedModule {
        container: file.container.container_id,
        members,
        owners,
        syntax,
        linked: BTreeMap::new(),
        imports: BTreeSet::new(),
    }))
}

fn scan(root: &Path, paths: impl IntoIterator<Item = String>) -> Result<Cached, String> {
    let discovery =
        WorkspaceDiscovery::new(root).select(|path| project::source_type(path).is_some());
    let approved = discovery.try_check(&paths.into_iter().collect::<Vec<_>>())?;
    let encodings = sace_host::SourceEncodings::load(root)?;
    let mut paths = approved.paths.into_iter().peekable();
    let mut facts = BTreeMap::new();
    while paths.peek().is_some() {
        let capacity = sace_host::sync_memory::batch_limit_bytes() / 16;
        let mut planned = 0_u64;
        let mut group = Vec::new();
        while let Some(path) = paths.peek().filter(|_| group.len() < SOURCE_BATCH) {
            discovery
                .check_path(path)
                .map_err(|error| error.to_string())?;
            let bytes = std::fs::symlink_metadata(root.join(path))
                .map_err(|error| error.to_string())?
                .len();
            if bytes > capacity || capacity == 0 {
                return Err(format!(
                    "TypeScript resolution input {path} exceeds the sync byte budget"
                ));
            }
            if planned.saturating_add(bytes) > capacity {
                break;
            }
            let Some(path) = paths.next() else { break };
            group.push((path, bytes));
            planned += bytes;
        }
        let modules =
            parallel_try_map_with_limit(&group, workers_for_batch()?, |(path, bytes)| {
                WorkspaceDiscovery::new(root)
                    .check_path(path)
                    .map_err(|error| error.to_string())?;
                let mut input = Vec::new();
                std::fs::File::open(root.join(path))
                    .and_then(|file| file.take(bytes.saturating_add(1)).read_to_end(&mut input))
                    .map_err(|error| error.to_string())?;
                if u64::try_from(input.len()) != Ok(*bytes) {
                    return Err(format!(
                        "TypeScript resolution input {path} changed while reading it"
                    ));
                }
                let source = encodings
                    .for_path(path)
                    .decode(input)
                    .map_err(|error| error.to_string())?;
                analyze(path, &source).map(|result| result.map(|facts| (path.clone(), facts)))
            })?;
        facts.extend(modules.into_iter().flatten());
    }
    Ok(facts)
}

fn skeleton(facts: &Cached) -> Snapshot {
    let mut view = Snapshot::default();
    for (path, module) in facts {
        let mut container =
            Container::new(module.container.clone(), LANGUAGE, "module", path, true);
        for member in &module.members {
            let symbol = member.shape(&module.container);
            container.members.push(symbol.symbol_id.clone());
            view.symbols.insert(symbol.symbol_id.clone(), symbol);
        }
        view.containers
            .insert(container.container_id.clone(), container);
    }
    view
}

fn workers_for_batch() -> Result<usize, String> {
    let budget = sace_host::sync_memory::batch_limit_bytes();
    if budget == 0 {
        return Err("TypeScript sync needs more memory headroom".into());
    }
    Ok(usize::try_from(budget / LINK_WORKER_BYTES)
        .unwrap_or(MAX_LINK_WORKERS)
        .clamp(1, MAX_LINK_WORKERS))
}

fn link(
    root: &Path,
    project: Option<&Path>,
    aliases: &BTreeMap<String, Vec<u8>>,
    checkout_paths: Option<PinnedSourceLookup>,
    facts: &mut Cached,
    scope: Option<(TypeHierarchy, &RelinkScope)>,
    mut visit: impl FnMut(&str, &str, &Linked, &Linked) -> Result<(), String>,
) -> Result<LinkObservation, String> {
    let shape = skeleton(facts);
    let mut index = with_source_aliases(SourceAliases::new(aliases.clone()), || {
        Index::with_checkout_paths(
            &shape,
            Some(root),
            project,
            &project::project,
            checkout_paths,
            true,
        )
    })?;
    index.memoize_module_paths();
    index.prepare(
        facts
            .iter()
            .map(|(path, module)| {
                (
                    path.clone(),
                    PreparedModule {
                        module: Arc::clone(&module.syntax),
                        has_children: module.members.iter().any(|member| member.parent.is_some()),
                    },
                )
            })
            .collect(),
    )?;
    let (selected, hierarchy_inputs) = match scope {
        Some((hierarchy, scope)) if scope.hierarchy_change.is_none() => {
            index.hierarchy = hierarchy;
            (Some(scope.files.clone()), None)
        }
        scope => {
            index.hierarchy = index.prepared_hierarchy(workers_for_batch()?)?;
            let providers = index
                .observed_graph_modules()
                .into_values()
                .flatten()
                .collect();
            let selected = scope.and_then(|(before, scope)| {
                let mut files = scope.files.clone();
                scope.hierarchy_change.as_ref()?.expand(
                    &before,
                    &index.hierarchy,
                    &shape,
                    facts,
                    &mut files,
                )?;
                Some(files)
            });
            (selected, Some(providers))
        }
    };
    let mut replay_files = 0;
    let mut pending = facts
        .iter_mut()
        .filter(|(path, _)| selected.as_ref().is_none_or(|paths| paths.contains(*path)));
    loop {
        let group: Vec<_> = pending.by_ref().take(LINK_BATCH).collect();
        if group.is_empty() {
            break;
        }
        replay_files += group.len();
        let linked = parallel_try_map_with_limit(&group, workers_for_batch()?, |(path, facts)| {
            let full = index.root.join(path);
            let mut refs = BTreeMap::new();
            for owner in &facts.owners {
                let edges = index.edges(&full, owner)?;
                if !edges.is_empty() {
                    refs.insert(owner.clone(), edges);
                }
            }
            Ok::<_, String>(refs)
        })?;
        for ((path, module), linked) in group.into_iter().zip(linked) {
            visit(path, &module.container, &module.linked, &linked)?;
            module.linked = linked;
        }
    }
    let mut routes = index.observed_graph_modules();
    let mut routes_changed = BTreeSet::new();
    for (path, module) in facts {
        let mut observed = routes.remove(path).unwrap_or_default();
        if selected.is_some() {
            observed.extend(module.imports.iter().cloned());
        }
        if module.imports != observed {
            module.imports = observed;
            routes_changed.insert(path.clone());
        }
    }
    Ok(LinkObservation {
        hierarchy: index.hierarchy,
        inputs: index.files.take_observed_inputs(),
        hierarchy_inputs,
        routes_changed,
        replayed_locally: selected.is_some(),
        replay_files,
    })
}

fn deserialize(
    mut records: BTreeMap<String, Vec<u8>>,
) -> Result<(Cached, Option<ResolverState>), String> {
    let state = records
        .remove(RESOLVER_STATE)
        .map(|record| serde_json::from_slice(&record))
        .transpose()
        .map_err(|error| error.to_string())?;
    let facts = records
        .into_iter()
        .map(|(path, bytes)| {
            serde_json::from_slice(&bytes)
                .map(|facts| (path, facts))
                .map_err(|error| error.to_string())
        })
        .collect::<Result<_, _>>()?;
    Ok((facts, state))
}

mod arc_module {
    use super::Module;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::Arc;

    pub(super) fn serialize<S: Serializer>(
        value: &Module,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<Module>, D::Error> {
        Module::deserialize(deserializer).map(Arc::new)
    }
}

fn bootstrap(
    input: &IndexedImport<'_>,
    project: Option<&Path>,
) -> Result<(Cached, ResolverState), String> {
    let trace = |message: &str| {
        if let Some(trace) = input.trace {
            trace(message);
        }
    };
    trace("TypeScript baseline checkout start");
    let baseline = (input.baseline)()?;
    trace("TypeScript baseline checkout ready");
    let paths: Vec<_> = input
        .store
        .list_containers_in_snapshot(input.base_snapshot, "")
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|container| container.language == LANGUAGE)
        .map(|container| container.path_meta)
        .collect();
    trace("TypeScript baseline container paths read");
    let facts = scan(&baseline.root, paths.iter().cloned())?;
    trace("TypeScript baseline sources parsed");
    if paths.iter().any(|path| !facts.contains_key(path)) {
        return Err("cannot establish TypeScript facts for every indexed baseline source".into());
    }
    let mut facts = facts;
    trace("TypeScript baseline links start");
    let observed = link(
        &baseline.root,
        project,
        &baseline.aliases,
        None,
        &mut facts,
        None,
        |_, _, _, _| Ok(()),
    )?;
    trace("TypeScript baseline links ready");
    let state = ResolverState {
        aliases_hash: sace_model::content_hash(&baseline.aliases),
        hierarchy: observed.hierarchy,
        inputs: Some(observed.inputs),
        hierarchy_inputs: observed.hierarchy_inputs,
    };
    Ok((facts, state))
}

fn replace_refs(
    snapshot: &mut Snapshot,
    container: &str,
    next: &Linked,
    previous: Option<&Linked>,
) {
    let Some(container) = snapshot.containers.get(container) else {
        return;
    };
    for owner in &container.members {
        let Some(symbol) = snapshot.symbols.get_mut(owner) else {
            continue;
        };
        if let Some(previous) = previous {
            if let Some(old) = previous.get(owner) {
                symbol.refs.retain(|edge| !old.contains(edge));
            }
        } else {
            // The extraction's local analysis can only see the changed slab. Preserve edges
            // owned by other languages and replace its native resolver output.
            symbol.refs.retain(|edge| {
                matches!(
                    edge.kind,
                    EdgeKind::CrossLangContract | EdgeKind::DerivesContract | EdgeKind::DocLink
                )
            });
        }
        if let Some(next) = next.get(owner) {
            symbol.refs.extend(next.iter().cloned());
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "opt-in indexed sync benchmark timings"
)]
pub(crate) fn reconcile(
    input: &IndexedImport<'_>,
    partial: &mut Snapshot,
    project: Option<&Path>,
) -> Result<Option<IndexedImportResult>, String> {
    let timings = std::env::var("SACE_IMPORT_TIMINGS").as_deref() == Ok("1");
    let load_start = timings.then(Instant::now);
    let adapter = format!(
        "{FACTS_SCHEMA}:{}",
        project.map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
    );
    let previous = input
        .store
        .load_incremental_semantics(input.before_source, &adapter)
        .map_err(|error| error.to_string())
        .and_then(|records| records.map(deserialize).transpose());
    let previous = match previous {
        Ok(previous) => previous,
        Err(error) => {
            if let Some(trace) = input.trace {
                trace(&format!(
                    "could not reuse TypeScript resolver facts: {error}"
                ));
            }
            None
        }
    };
    let cache_hit = previous.is_some();
    let (mut facts, previous_state) = if let Some(facts) = previous {
        facts
    } else {
        let (facts, state) = bootstrap(input, project)?;
        (facts, Some(state))
    };
    let mut semantics = Vec::new();
    if !cache_hit && input.before_source != input.target_source {
        let mut entries: BTreeMap<_, _> = facts
            .iter()
            .map(|(path, module)| {
                serde_json::to_vec(module)
                    .map(|bytes| (path.clone(), Some(bytes)))
                    .map_err(|error| error.to_string())
            })
            .collect::<Result<_, _>>()?;
        entries.insert(
            RESOLVER_STATE.into(),
            Some(serde_json::to_vec(&previous_state).map_err(|error| error.to_string())?),
        );
        semantics.push(IndexedImportSemantics {
            adapter: adapter.clone(),
            source: Some(input.before_source.to_owned()),
            parent_source: None,
            entries,
            publication: IncrementalSemanticsPublication::RequireIdentical,
        });
    }
    let load = load_start.map_or(Duration::ZERO, |start| start.elapsed());
    let scan_start = timings.then(Instant::now);
    let changed: BTreeSet<_> = partial
        .containers
        .values()
        .filter(|container| container.language == LANGUAGE)
        .map(|container| container.path_meta.clone())
        .collect();
    let removed: BTreeSet<_> = input
        .removed_paths
        .iter()
        .chain(
            input
                .changed_paths
                .iter()
                .filter(|path| !changed.contains(*path)),
        )
        .filter(|path| facts.contains_key(*path))
        .cloned()
        .collect();
    let updated = scan(input.target_root, changed.iter().cloned())?;
    if changed.iter().any(|path| !updated.contains_key(path)) {
        return Err("changed TypeScript source is missing from the pinned revision".into());
    }
    let aliases_hash = sace_model::content_hash(input.aliases);
    let local_scope = previous_state
        .as_ref()
        .and_then(|state| relink_scope(input, state, &aliases_hash, &facts, &updated, &removed));
    for path in &removed {
        facts.remove(path);
    }
    facts.extend(updated);

    let scan = scan_start.map_or(Duration::ZERO, |start| start.elapsed());
    let link_start = timings.then(Instant::now);
    let mut dirty = changed.clone();
    let (local_plan, prior_inputs, prior_hierarchy_inputs) = previous_state
        .zip(local_scope.as_ref())
        .map_or((None, None, None), |(state, paths)| {
            (
                Some((state.hierarchy, paths)),
                state.inputs,
                state.hierarchy_inputs,
            )
        });
    let mut observed = link(
        input.target_root,
        project,
        input.aliases,
        Some(Arc::clone(input.target_path_exists)),
        &mut facts,
        local_plan,
        |path, container, before, after| {
            if changed.contains(path) {
                replace_refs(partial, container, after, None);
            } else if before != after {
                // Fetch only old files whose native links changed. Sending the whole affected
                // container preserves its membership while the commit writer compares records.
                let mut original = input
                    .store
                    .get_container_slice(
                        input.base_snapshot,
                        &BTreeSet::from([container.to_owned()]),
                    )
                    .map_err(|error| error.to_string())?;
                if !original.containers.contains_key(container) {
                    return Err(format!("indexed TypeScript container {path} is missing"));
                }
                replace_refs(&mut original, container, after, Some(before));
                partial.containers.extend(original.containers);
                partial.symbols.extend(original.symbols);
                dirty.insert(path.to_owned());
            }
            Ok(())
        },
    )?;

    let link = link_start.map_or(Duration::ZERO, |start| start.elapsed());
    let replayed_locally = observed.replayed_locally;
    let replay_files = observed.replay_files;
    let hierarchy_rebuilt = observed.hierarchy_inputs.is_some();
    let encode_start = timings.then(Instant::now);
    let module_count = facts.len();
    let rooted = input.before_source == input.target_source;
    let mut entries: BTreeMap<_, _> = if rooted {
        BTreeMap::new()
    } else {
        removed.into_iter().map(|path| (path, None)).collect()
    };
    for (path, module) in facts {
        if rooted || dirty.contains(&path) || observed.routes_changed.contains(&path) {
            let bytes = serde_json::to_vec(&module).map_err(|error| error.to_string())?;
            entries.insert(path, Some(bytes));
        }
    }
    if rooted
        || !replayed_locally
        || hierarchy_rebuilt
        || prior_inputs
            .as_ref()
            .is_some_and(|prior| observed.inputs.has_new_paths(prior))
    {
        let complete_inputs = !replayed_locally || prior_inputs.is_some();
        if let Some(prior) = prior_inputs {
            observed.inputs.extend(prior);
        }
        let state = ResolverState {
            aliases_hash,
            hierarchy: observed.hierarchy,
            inputs: complete_inputs.then_some(observed.inputs),
            hierarchy_inputs: observed.hierarchy_inputs.or(prior_hierarchy_inputs),
        };
        entries.insert(
            RESOLVER_STATE.into(),
            Some(serde_json::to_vec(&state).map_err(|error| error.to_string())?),
        );
    }
    if timings {
        let encode = encode_start.map_or(Duration::ZERO, |start| start.elapsed());
        eprintln!(
            "[sace-indexed-sync:ts] cache_hit={cache_hit} local_links={replayed_locally} modules={module_count} replay_files={replay_files} parsed={} relinked={} load={}ms scan={}ms link={}ms encode={}ms hierarchy_rebuilt={hierarchy_rebuilt}",
            changed.len(),
            dirty.len().saturating_sub(changed.len()),
            load.as_millis(),
            scan.as_millis(),
            link.as_millis(),
            encode.as_millis(),
        );
    }
    semantics.push(IndexedImportSemantics {
        adapter,
        source: None,
        parent_source: (!rooted).then(|| input.before_source.to_owned()),
        entries,
        publication: if rooted {
            IncrementalSemanticsPublication::RequireIdentical
        } else {
            // A locally replayed revision retains a conservative union of observed inputs.
            // Other traversals can certify the same revision with a different superset.
            IncrementalSemanticsPublication::KeepExisting
        },
    });
    Ok(Some(IndexedImportResult { semantics }))
}

#[cfg(test)]
mod tests;
