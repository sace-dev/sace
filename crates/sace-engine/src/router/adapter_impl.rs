use super::{Routed, RouterAdapter, router_diag, router_not_run, strip_contract_edges};
use crate::adapter::{
    CompatClass, ContainerMoveRequest, InMemoryParseError, LanguageAdapter, MovePlan, ParsedSymbol,
    SoundnessMode, SplicePolicy,
};
use crate::cross_lang;
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer, Snapshot,
    SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

/// The router's half of an analysis: replace the child's cross-language edges with ones resolved
/// against the full overlay and re-attach the schema its contract must carry.
fn link_cross_language(
    overlay_snapshot: &Snapshot,
    symbol: &SymbolVersion,
    mut analysis: crate::adapter::SymbolAnalysis,
) -> crate::adapter::SymbolAnalysis {
    // Cross-language directives and boundary lines are scanned on the symbol as it will be
    // stored: with the doc and the contract the child just re-extracted from the body (a
    // stale doc or contract must never decide a binding).
    let stale_doc = analysis.doc.as_ref().filter(|d| **d != symbol.doc);
    let fresh: std::borrow::Cow<'_, SymbolVersion> =
        if stale_doc.is_some() || analysis.contract != symbol.contract {
            let mut s = symbol.clone();
            if let Some(doc) = stale_doc {
                s.doc.clone_from(doc);
            }
            s.contract.clone_from(&analysis.contract);
            std::borrow::Cow::Owned(s)
        } else {
            std::borrow::Cow::Borrowed(symbol)
        };
    analysis
        .refs
        .retain(|e| e.kind != EdgeKind::CrossLangContract);
    analysis
        .refs
        .extend(cross_lang::extract_contract_edges(overlay_snapshot, &fresh));
    // Angular templates: from the child's FRESH refs (never the stored, pre-edit ones).
    let angular = cross_lang::angular::template_edges(overlay_snapshot, &analysis.refs);
    analysis.refs.extend(angular);
    analysis.contract = cross_lang::contract_with_schema(&fresh, &analysis.contract);
    analysis
}

impl LanguageAdapter for RouterAdapter {
    fn is_wildcard_import_line(&self, language: &str, line: &str) -> bool {
        self.adapter_for(language)
            .is_some_and(|adapter| adapter.is_wildcard_import_line(language, line))
    }

    fn language(&self) -> &str {
        match self.routes.keys().next() {
            Some(only) if self.routes.len() == 1 => only,
            _ => &self.label,
        }
    }

    fn soundness_mode(&self) -> SoundnessMode {
        if !self.routes.is_empty()
            && self
                .routes
                .values()
                .all(|r| r.mode == SoundnessMode::StaticSound)
        {
            SoundnessMode::StaticSound
        } else {
            SoundnessMode::DynamicPartial
        }
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        if writes.is_empty() {
            return BTreeMap::new();
        }
        self.derived_write_passes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut by_lang: BTreeMap<&str, BTreeMap<SymbolId, SymbolVersion>> = BTreeMap::new();
        for (sid, sv) in writes {
            by_lang
                .entry(sv.language.as_str())
                .or_default()
                .insert(sid.clone(), strip_contract_edges(sv));
        }
        let mut out = BTreeMap::new();
        for (lang, lang_writes) in by_lang {
            if let Some(child) = self.adapter_for(lang) {
                let slice = Self::language_view_for_writes(snapshot, lang, &lang_writes);
                for (sid, mut derived) in child.compute_derived_writes(&slice, &lang_writes) {
                    // Derived writes keep the contract edges their stored version carries.
                    if let Some(prev) = writes.get(&sid).or_else(|| snapshot.symbols.get(&sid)) {
                        derived.refs.extend(
                            prev.refs
                                .iter()
                                .filter(|e| e.kind == EdgeKind::CrossLangContract)
                                .cloned(),
                        );
                    }
                    derived.contract =
                        cross_lang::contract_with_schema(&derived, &derived.contract);
                    derived.rehash();
                    out.insert(sid, derived);
                }
            }
        }
        out
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.language != new.language {
            return CompatClass::Breaking;
        }
        let (old_native, new_native) = (
            cross_lang::strip_schema_suffix(old),
            cross_lang::strip_schema_suffix(new),
        );
        let native = self
            .adapter_for(&old.language)
            .map_or(CompatClass::Unknown, |child| {
                child.classify_compat(&old_native, &new_native)
            });
        // Same native contract but a different cross-language schema: the wire shape changed.
        if native == CompatClass::Identical && old.contract_hash != new.contract_hash {
            CompatClass::Breaking
        } else {
            native
        }
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        self.impacted_many(snapshot, &BTreeSet::from([target.clone()]))
    }

    /// One pass for the cross-language peers, then each child once with all its targets: in place
    /// when it can ([`LanguageAdapter::impacted_in_language`]), else on ONE view of its language.
    fn impacted_many(
        &self,
        snapshot: &Snapshot,
        targets: &BTreeSet<SymbolId>,
    ) -> BTreeSet<SymbolId> {
        let mut out = cross_lang::contract_impacted_many(snapshot, targets);
        let mut by_language: BTreeMap<&str, BTreeSet<SymbolId>> = BTreeMap::new();
        let mut unknown = BTreeSet::new();
        for target in targets {
            match snapshot.symbols.get(target) {
                Some(symbol) if self.adapter_for(&symbol.language).is_some() => by_language
                    .entry(symbol.language.as_str())
                    .or_default()
                    .insert(target.clone()),
                _ => unknown.insert(target.clone()),
            };
        }
        for (language, group) in by_language {
            let Some(child) = self.adapter_for(language) else {
                continue;
            };
            if let Some(dependents) = child.impacted_in_language(snapshot, language, &group) {
                out.extend(dependents);
            } else {
                out.extend(child.impacted_many(&Self::language_view(snapshot, language), &group));
            }
        }
        if !unknown.is_empty() {
            // Unknown language: conservative reverse-edge + structural-child scan.
            for (sid, sv) in snapshot.live_symbols() {
                let hit = |to: &SymbolId| to != sid && unknown.contains(to);
                if sv.parent_id.as_ref().is_some_and(hit)
                    || sv.refs.iter().any(|e| e.kind.is_resolved() && hit(&e.to))
                {
                    out.insert(sid.clone());
                }
            }
        }
        out
    }

    fn validation_auxiliary_files(&self) -> Vec<String> {
        self.routes
            .values()
            .flat_map(|route| route.adapter.known_validation_auxiliary_files())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Union over the routes, each asked with its own validation view and its own symbols.
    fn validation_referenced_paths(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for (lang, route) in &self.routes {
            let ids: BTreeSet<SymbolId> = to_check
                .iter()
                .filter(|id| {
                    snapshot
                        .symbols
                        .get(*id)
                        .is_some_and(|sv| sv.language == *lang)
                })
                .cloned()
                .collect();
            if ids.is_empty() {
                continue;
            }
            let auxiliary = route.adapter.validation_auxiliary_files();
            out.extend(
                route.adapter.validation_referenced_paths(
                    &validation_view(snapshot, lang, &auxiliary),
                    &ids,
                ),
            );
        }
        out
    }

    fn advisories_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<sace_model::AdapterAdvisory> {
        let mut groups: BTreeMap<&str, BTreeSet<SymbolId>> = BTreeMap::new();
        for id in to_check {
            if let Some(symbol) = overlay_snapshot.symbols.get(id) {
                groups
                    .entry(&symbol.language)
                    .or_default()
                    .insert(id.clone());
            }
        }
        let mut advisories = Vec::new();
        for (language, ids) in groups {
            if let Some(route) = self.routes.get(language) {
                let auxiliary = route.adapter.validation_auxiliary_files();
                let slice = validation_view(overlay_snapshot, language, &auxiliary);
                advisories.extend(route.adapter.advisories_scoped(&slice, &ids));
            }
        }
        advisories.sort_unstable();
        advisories.dedup();
        advisories
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped_with_hints(
            overlay_snapshot,
            to_check,
            crate::adapter::ValidationHints::default(),
        )
    }

    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: crate::adapter::ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        let mut diags: Vec<Diagnostic> = Vec::new();
        let mut groups: BTreeMap<&str, BTreeSet<SymbolId>> = BTreeMap::new();
        for sid in to_check {
            let Some(sv) = overlay_snapshot.symbols.get(sid) else {
                continue;
            };
            if !self.routes.contains_key(&sv.language) {
                diags.push(router_not_run(
                    sid,
                    format!(
                        "symbol language `{}` has no registered adapter (registered: {}); refusing to approve it unchecked",
                        sv.language,
                        self.languages().join(", ")
                    ),
                ));
                continue;
            }
            if sv.alive
                && let Some(ctr) = overlay_snapshot.containers.get(&sv.container_id)
                && ctr.language != sv.language
            {
                diags.push(router_diag(
                    sid,
                    format!(
                        "symbol language `{}` does not match its container `{}` language `{}`",
                        sv.language, ctr.container_id, ctr.language
                    ),
                ));
                continue;
            }
            groups
                .entry(sv.language.as_str())
                .or_default()
                .insert(sid.clone());
        }
        let mut jobs = Vec::new();
        for (lang, route) in &self.routes {
            let mut ids = groups.remove(lang.as_str()).unwrap_or_default();
            let base_count = ids.len();
            let auxiliary = if ids.is_empty() {
                route.adapter.known_validation_auxiliary_files()
            } else {
                route.adapter.validation_auxiliary_files()
            };
            if !auxiliary.is_empty() {
                ids.extend(
                    to_check
                        .iter()
                        .filter(|id| {
                            overlay_snapshot
                                .symbols
                                .get(*id)
                                .and_then(|sv| overlay_snapshot.containers.get(&sv.container_id))
                                .is_some_and(|c| {
                                    crate::adapter::matches_validation_auxiliary_file(
                                        &c.path_meta,
                                        &auxiliary,
                                    )
                                })
                        })
                        .cloned(),
                );
            }
            if ids.is_empty() {
                continue;
            }
            jobs.push((
                lang.as_str(),
                route.adapter.as_ref(),
                ids,
                auxiliary,
                base_count,
            ));
        }
        let validate = |(lang, adapter, ids, auxiliary, base_count): (
            &str,
            &dyn LanguageAdapter,
            BTreeSet<SymbolId>,
            Vec<String>,
            usize,
        )| {
            let route_hints = crate::adapter::ValidationHints {
                direct_packages_only: hints.direct_packages_only
                    && ids.len() == base_count
                    && base_count == to_check.len(),
                ..hints.clone()
            };
            let slice = validation_view(overlay_snapshot, lang, &auxiliary);
            let (slice, input_diags) =
                self.with_validation_inputs(overlay_snapshot, adapter, slice, &ids);
            if !input_diags.is_empty() {
                return input_diags;
            }
            let mut diagnostics = adapter
                .validate_scoped_with_hints(&slice, &ids, route_hints)
                .err()
                .unwrap_or_default();
            diagnostics.sort_by(|a, b| {
                (&a.symbol_id, a.line, &a.message, &a.suggestion).cmp(&(
                    &b.symbol_id,
                    b.line,
                    &b.message,
                    &b.suggestion,
                ))
            });
            diagnostics
        };
        if jobs.len() <= 1 {
            diags.extend(jobs.into_iter().flat_map(validate));
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = jobs
                    .into_iter()
                    .map(|job| (job.2.iter().next().cloned(), scope.spawn(|| validate(job))))
                    .collect();
                // Merge in route order, regardless of which validator finishes first.
                for (symbol, handle) in handles {
                    match handle.join() {
                        Ok(more) => diags.extend(more),
                        Err(_) => diags.push(router_not_run(
                            &symbol.unwrap_or_default(),
                            "language validator stopped unexpectedly".to_string(),
                        )),
                    }
                }
            });
        }
        if let Err(more) = cross_lang::validate_cross_lang_contracts(overlay_snapshot, to_check) {
            diags.extend(more);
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
        let child = self.route(&ctr.language)?;
        child.project_container(&Self::language_view(snapshot, &ctr.language), container_id)
    }

    fn splice_policy(&self, language: &str) -> SplicePolicy {
        self.route(language)
            .map_or(SplicePolicy::default(), |child| {
                child.splice_policy(language)
            })
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        self.analyze_symbol_with_doc(overlay_snapshot, symbol)
            .map(|a| (a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<crate::adapter::SymbolAnalysis, String> {
        let child = self.route(&symbol.language)?;
        let slice = Self::language_view(overlay_snapshot, &symbol.language);
        let analysis = child.analyze_symbol_with_doc(&slice, &strip_contract_edges(symbol))?;
        Ok(link_cross_language(overlay_snapshot, symbol, analysis))
    }

    fn analyze_symbols_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbols: &[&SymbolVersion],
    ) -> Option<Vec<Result<crate::adapter::SymbolAnalysis, String>>> {
        // One language view for the whole batch: the per-call copy is what a bulk move paid
        // per symbol. A mixed-language batch is analysed one symbol at a time.
        let language = &symbols.first()?.language;
        if symbols.iter().any(|symbol| symbol.language != *language) {
            return None;
        }
        let child = self.adapter_for(language)?;
        let slice = Self::language_view(overlay_snapshot, language);
        let stripped: Vec<SymbolVersion> =
            symbols.iter().map(|sv| strip_contract_edges(sv)).collect();
        let done = child.analyze_symbols_with_doc(&slice, &stripped.iter().collect::<Vec<_>>())?;
        Some(
            symbols
                .iter()
                .zip(done)
                .map(|(symbol, analysis)| {
                    analysis.map(|a| link_cross_language(overlay_snapshot, symbol, a))
                })
                .collect(),
        )
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        match self.routes.values().next() {
            Some(only) if self.routes.len() == 1 => only.adapter.parse_symbol(body),
            _ => Err(format!(
                "polyglot router ({}) needs the target language: use parse_symbol_in_language",
                self.languages().join(", ")
            )),
        }
    }

    fn parse_symbol_in_language(&self, language: &str, body: &str) -> Result<ParsedSymbol, String> {
        self.route(language)?
            .parse_symbol_in_language(language, body)
    }

    /// Every specific route imports first; the fallback route (if any) keeps only the files no
    /// specific route imported or owns (see [`Self::register_fallback`]). When `candidates` is
    /// discovered upfront, the fallback runs in the same parallel scope on its disjoint partition
    /// and is still filtered against `claimed` after join.
    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        self.import_with_source_aliases(repo_root, None, &BTreeMap::new())
    }

    fn import_with_source_aliases(
        &self,
        repo_root: &str,
        paths: Option<&[String]>,
        aliases: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Snapshot, String> {
        if let Some(paths) = paths {
            return self.import_source_files(repo_root, paths, aliases);
        }
        let fallback = self.fallback.as_deref();
        let discovery = self
            .routes
            .iter()
            .filter(|(lang, _)| Some(lang.as_str()) != fallback)
            .find_map(|(_, route)| route.discover_import_paths);
        let candidates = discovery
            .map(|discover| discover(repo_root))
            .transpose()?
            .flatten();
        let fallback_route = fallback.and_then(|f| self.routes.get_key_value(f));
        let parallel_fallback = candidates.is_some() && fallback_route.is_some();
        let mut routes: Vec<_> = self
            .routes
            .iter()
            .filter(|(lang, _)| Some(lang.as_str()) != fallback)
            .collect();
        if parallel_fallback && let Some(route) = fallback_route {
            routes.push(route);
        }
        let import = |(lang, r): (&String, &Routed)| {
            let is_fallback = Some(lang.as_str()) == fallback;
            let imported = if let Some(paths) = candidates
                .as_deref()
                .filter(|_| is_fallback || r.discover_import_paths.is_some())
            {
                let selected: Vec<_> = paths
                    .iter()
                    .filter(|path| self.language_of_path(path) == Some(lang.as_str()))
                    .cloned()
                    .collect();
                r.adapter
                    .import_with_source_aliases(repo_root, Some(&selected), aliases)
            } else {
                r.adapter
                    .import_with_source_aliases(repo_root, None, aliases)
            };
            let part = imported.map_err(|e| format!("`{lang}` import_repo failed: {e}"))?;
            if is_fallback {
                Ok((lang.clone(), part))
            } else {
                Ok((lang.clone(), self.scoped_part(lang, part)))
            }
        };
        let mut parts = if routes.len() <= 1 {
            routes
                .into_iter()
                .map(import)
                .collect::<Result<Vec<_>, String>>()?
        } else {
            std::thread::scope(|scope| {
                let workers: Vec<_> = routes
                    .into_iter()
                    .map(|(lang, route)| {
                        // A child can parse deeply nested source on this thread for small imports.
                        let worker = std::thread::Builder::new()
                            .stack_size(64 << 20)
                            .spawn_scoped(scope, move || import((lang, route)))
                            .map_err(|err| {
                                format!("`{lang}` import_repo worker could not start: {err}")
                            });
                        (lang, worker)
                    })
                    .collect();
                // Join every worker, then return the first failure in route order.
                workers
                    .into_iter()
                    .map(|(lang, worker)| {
                        worker?
                            .join()
                            .map_err(|_| format!("`{lang}` import_repo worker panicked"))?
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .collect::<Result<Vec<_>, String>>()
            })?
        };
        if parallel_fallback {
            if let Some((lang, part)) = parts.pop() {
                let claimed: BTreeSet<String> = parts
                    .iter()
                    .flat_map(|(_, p)| p.containers.values().map(|c| c.path_meta.clone()))
                    .collect();
                let filtered = self.scoped_part(&lang, self.fallback_part(part, &claimed));
                parts.push((lang, filtered));
            }
        } else if let Some((lang, r)) = fallback_route {
            let claimed: BTreeSet<String> = parts
                .iter()
                .flat_map(|(_, p)| p.containers.values().map(|c| c.path_meta.clone()))
                .collect();
            let fallback_paths;
            let fallback_candidates = if let Some(discover) = r.discover_import_paths {
                fallback_paths = discover(repo_root)?;
                fallback_paths.as_deref()
            } else {
                None
            };
            let imported = if let Some(paths) = fallback_candidates {
                let selected: Vec<_> = paths
                    .iter()
                    .filter(|path| {
                        !claimed.contains(path.as_str())
                            && self.language_of_path(path) == Some(lang.as_str())
                    })
                    .cloned()
                    .collect();
                r.adapter
                    .import_with_source_aliases(repo_root, Some(&selected), aliases)
            } else {
                r.adapter
                    .import_with_source_aliases(repo_root, None, aliases)
            };
            let part = imported.map_err(|e| format!("`{lang}` import_repo failed: {e}"))?;
            parts.push((
                lang.clone(),
                self.scoped_part(lang, self.fallback_part(part, &claimed)),
            ));
        }
        Self::merge_language_snapshots(parts)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        self.import_source_files(repo_root, rel_paths, &BTreeMap::new())
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        self.language_of_path(path).map(ToString::to_string)
    }

    fn finalize_contract(&self, symbol: &SymbolVersion, contract: &Contract) -> Contract {
        let native = self.adapter_for(&symbol.language).map_or_else(
            || cross_lang::strip_schema_suffix(contract),
            |child| {
                child.finalize_contract(
                    &strip_contract_edges(symbol),
                    &cross_lang::strip_schema_suffix(contract),
                )
            },
        );
        cross_lang::contract_with_schema(symbol, &native)
    }

    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        let mut out = cross_lang::contract_peer_patterns(symbol);
        if let Some(child) = self.adapter_for(&symbol.language) {
            out.extend(child.analysis_seed_patterns(symbol));
        }
        out
    }

    fn local_analysis(
        &self,
        symbol: &SymbolVersion,
        container: &sace_model::Container,
    ) -> Option<crate::adapter::LocalAnalysis> {
        self.adapter_for(&symbol.language)
            .and_then(|child| child.local_analysis(symbol, container))
    }

    fn module_requests(&self, symbol: &SymbolVersion) -> Vec<String> {
        self.adapter_for(&symbol.language)
            .map_or_else(Vec::new, |child| child.module_requests(symbol))
    }

    fn link_partial_import(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<(), String> {
        self.link_partial_import_at(context, partial, None)
    }

    fn supports_sparse_indexed_import(&self) -> bool {
        self.routes
            .values()
            .all(|route| route.adapter.supports_sparse_indexed_import())
    }

    fn sparse_indexed_import_auxiliary_file(&self, path: &str) -> bool {
        self.routes
            .values()
            .any(|route| route.adapter.sparse_indexed_import_auxiliary_file(path))
    }

    fn reconcile_indexed_import(
        &self,
        input: &crate::IndexedImport<'_>,
        partial: &mut Snapshot,
    ) -> Result<Option<crate::IndexedImportResult>, String> {
        self.reconcile_indexed_routes(input, partial)
    }

    fn is_import_resolution_input(&self, path: &str) -> bool {
        path == crate::bridges::RULES_PATH
            || self
                .routes
                .values()
                .any(|route| route.adapter.is_import_resolution_input(path))
    }

    fn preserve_import_links(
        &self,
        previous: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<bool, String> {
        self.preserve_local_import_links(previous, partial)
    }

    fn link_partial_import_at(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
        repo_root: Option<&std::path::Path>,
    ) -> Result<(), String> {
        // Resolve contract edges of the re-imported symbols against `context + partial` (the
        // partial wins), so a consumer whose producer was not re-imported keeps its edge.
        let paths: BTreeSet<&str> = partial
            .containers
            .values()
            .map(|container| container.path_meta.as_str())
            .collect();
        // Hide old containers before taking language views. A file can change its route
        // between imports, so the replacement can belong to a different language.
        let replaced: BTreeSet<ContainerId> = context
            .containers
            .iter()
            .filter(|(id, container)| {
                partial.containers.contains_key(*id) || paths.contains(container.path_meta.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        drop(paths);

        let mut linked_parts = Vec::new();
        for (language, route) in &self.routes {
            let mut part = Self::language_view(partial, language).into_owned();
            if part.containers.is_empty() && part.symbols.is_empty() {
                continue;
            }
            let native = Self::retained_context(context, &replaced, partial, Some(language));
            route
                .adapter
                .link_partial_import_at(&native, &mut part, repo_root)
                .map_err(|error| format!("`{language}` link_partial_import failed: {error}"))?;
            linked_parts.push(part);
        }
        for part in linked_parts {
            partial.containers.extend(part.containers);
            partial.symbols.extend(part.symbols);
        }
        let mut view = Self::retained_context(context, &replaced, partial, None);
        view.containers.extend(partial.containers.clone());
        view.symbols.extend(partial.symbols.clone());
        // One linker for the whole partial: a large sync must not rescan `view` per symbol.
        // @sace-calls edges
        let mut linker = cross_lang::ContractLinker::new(&view);
        for sv in partial.symbols.values_mut() {
            let edges = linker.edges(sv);
            let mut touched = cross_lang::set_contract_edges(sv, edges);
            let contract = cross_lang::contract_with_schema(sv, &sv.contract);
            if contract != sv.contract {
                sv.contract = contract;
                touched = true;
            }
            if touched {
                sv.rehash();
            }
        }
        partial.compute_id();
        Ok(())
    }

    fn rename_symbol_body(
        &self,
        language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        self.route(language)?
            .rename_symbol_body(language, body, old_name, new_name, is_definition)
    }

    /// [`Self::import_files`] of one in-memory file: routed by `path` like the import, the
    /// child's partial merged the same way (cross-language contract edges, `snapshot_id`). A
    /// child that needs the file on disk reports [`InMemoryParseError::RequiresDisk`].
    fn parse_in_memory(&self, path: &str, content: &str) -> Result<Snapshot, InMemoryParseError> {
        let Some(lang) = self.language_of_path(path) else {
            return Self::merge_language_snapshots(Vec::new()).map_err(InMemoryParseError::Failed);
        };
        let part = self
            .route(lang)
            .map_err(InMemoryParseError::Failed)?
            .parse_in_memory(path, content)
            .map_err(|error| match error {
                InMemoryParseError::RequiresDisk => InMemoryParseError::RequiresDisk,
                InMemoryParseError::Failed(e) => {
                    InMemoryParseError::Failed(format!("`{lang}` import_files failed: {e}"))
                }
            })?;
        Self::merge_language_snapshots(vec![(lang.to_string(), part)])
            .map_err(InMemoryParseError::Failed)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        self.adapter_for(&symbol.language)
            .is_some_and(|child| child.is_public(symbol))
    }

    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        self.adapter_for(&symbol.language)
            .is_some_and(|child| child.is_test(symbol))
    }

    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        self.adapter_for(&symbol.language)
            .map_or(0, |child| child.skipped_test_markers(symbol))
    }

    fn has_skipped_test(&self, symbol: &SymbolVersion) -> bool {
        self.adapter_for(&symbol.language)
            .is_some_and(|child| child.has_skipped_test(symbol))
    }

    /// Union over every route, so a probe finds tests of any registered language.
    fn test_probe_markers(&self) -> Vec<String> {
        self.routes
            .values()
            .flat_map(|route| route.adapter.test_probe_markers())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn move_advisory_candidate(&self, language: &str) -> Option<fn(&str) -> bool> {
        self.adapter_for(language)?
            .move_advisory_candidate(language)
    }

    /// Routed by the language of the moved containers (a directory `from_path` counts every
    /// container under it): one bulk move never spans languages, and the child sees its whole
    /// language slice, since callers anywhere in that language may need rewriting.
    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[ContainerMoveRequest],
    ) -> Result<MovePlan, String> {
        let language = move_language(snapshot.containers.values(), moves)?;
        self.route(&language)?
            .plan_move_containers(&Self::language_view(snapshot, &language), moves)
    }
    fn resolve_definition_on_main(
        &self,
        language: &str,
        container_path: &str,
        line_1_based: usize,
        character_0_based: usize,
    ) -> Option<(String, usize)> {
        self.adapter_for(language)?.resolve_definition_on_main(
            language,
            container_path,
            line_1_based,
            character_0_based,
        )
    }
    fn resolve_references_on_main(
        &self,
        language: &str,
        container_path: &str,
        line_1_based: usize,
        character_0_based: usize,
    ) -> Option<Vec<(String, usize)>> {
        self.adapter_for(language)?.resolve_references_on_main(
            language,
            container_path,
            line_1_based,
            character_0_based,
        )
    }
    fn unresolved_member_call_scope_compatible(
        &self,
        language: &str,
        target_path: &str,
        caller_path: &str,
        read_file: &mut dyn FnMut(&str) -> Option<String>,
    ) -> bool {
        self.adapter_for(language).is_none_or(|adapter| {
            adapter.unresolved_member_call_scope_compatible(
                language,
                target_path,
                caller_path,
                read_file,
            )
        })
    }
}

/// The single language of every container a bulk move touches (`from_path` exact, else every
/// container under it as a directory prefix).
pub fn move_language<'a>(
    containers: impl IntoIterator<Item = &'a sace_model::Container>,
    moves: &[ContainerMoveRequest],
) -> Result<String, String> {
    if moves.is_empty() {
        return Err("plan_move_containers: `moves` is empty".into());
    }
    let paths: BTreeMap<&str, &str> = containers
        .into_iter()
        .map(|c| (c.path_meta.as_str(), c.language.as_str()))
        .collect();
    let mut languages: BTreeSet<&str> = BTreeSet::new();
    for m in moves {
        let from = m.from_path.trim_start_matches("./").trim_end_matches('/');
        let dir = format!("{from}/");
        let mut found = false;
        if let Some(language) = paths.get(from) {
            languages.insert(*language);
            found = true;
        } else {
            for (_, language) in paths
                .range(dir.as_str()..)
                .take_while(|(path, _)| path.starts_with(&dir))
            {
                languages.insert(*language);
                found = true;
            }
        }
        if !found {
            return Err(format!(
                "plan_move_containers: no container at or under `{}`",
                m.from_path
            ));
        }
    }
    match languages.len() {
        1 => Ok(languages.into_iter().next().unwrap_or_default().to_string()),
        _ => Err(format!(
            "plan_move_containers: one bulk move must stay in one language, got {}",
            languages.into_iter().collect::<Vec<_>>().join(", ")
        )),
    }
}

/// A validator sees its own language plus the files it declares as build inputs.
fn validation_view<'a>(
    snapshot: &'a Snapshot,
    language: &str,
    auxiliary: &[String],
) -> std::borrow::Cow<'a, Snapshot> {
    if auxiliary.is_empty() {
        return RouterAdapter::language_view(snapshot, language);
    }
    let inputs: BTreeSet<&str> = snapshot
        .containers
        .iter()
        .filter(|(_, c)| {
            c.language != language
                && crate::adapter::matches_validation_auxiliary_file(&c.path_meta, auxiliary)
        })
        .map(|(id, _)| id.as_str())
        .collect();
    if inputs.is_empty() {
        return RouterAdapter::language_view(snapshot, language);
    }
    let mut view = RouterAdapter::language_slice(snapshot, language);
    view.containers.extend(
        snapshot
            .containers
            .iter()
            .filter(|(id, _)| inputs.contains(id.as_str()))
            .map(|(id, container)| (id.clone(), container.clone())),
    );
    view.symbols.extend(
        snapshot
            .symbols
            .iter()
            .filter(|(_, sv)| inputs.contains(sv.container_id.as_str()))
            .map(|(id, sv)| (id.clone(), strip_contract_edges(sv))),
    );
    std::borrow::Cow::Owned(view)
}

/// Files visible to a full repository import. `None` delegates to the adapter's own discovery.
pub type DiscoverImportPaths = fn(&str) -> Result<Option<Vec<String>>, String>;
