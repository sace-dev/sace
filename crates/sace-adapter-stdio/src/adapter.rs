use super::StdioAdapter;
use crate::conventions;
use crate::process::{CallError, is_unknown_method};
use sace_engine::{
    CompatClass, ContainerMoveRequest, InMemoryParseError, LanguageAdapter, MovePlan, ParsedSymbol,
    SoundnessMode, SymbolAnalysis,
};
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;

impl LanguageAdapter for StdioAdapter {
    fn is_wildcard_import_line(&self, language: &str, line: &str) -> bool {
        // The Go sidecar projects dot imports as individual import lines.
        let line = line.trim_start();
        self.language == "go"
            && language == "go"
            && (line.starts_with("import . ") || line.starts_with("import .\""))
    }

    fn language(&self) -> &str {
        &self.language
    }

    fn soundness_mode(&self) -> SoundnessMode {
        self.mode
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let seeds: BTreeSet<ContainerId> =
            writes.values().map(|sv| sv.container_id.clone()).collect();
        let sliced = Self::slice_closure(snapshot, &seeds);
        let Ok(val) = self.call(
            "compute_derived_writes",
            SnapshotParams {
                snapshot: &sliced,
                rest: json!({ "writes": writes }),
            },
        ) else {
            return BTreeMap::new();
        };
        val.get("derived_writes")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        let Ok(val) = self.call("classify_compat", json!({ "old": old, "new": new })) else {
            return CompatClass::Unknown;
        };
        val.get("compat")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or(CompatClass::Unknown)
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        if snapshot.containers.len() > 64 {
            // Fast O(N) local scan for direct reverse-refs & structural children, avoiding
            // multi-megabyte JSON serialization on huge monorepos.
            let mut out = BTreeSet::new();
            for sv in snapshot.symbols.values() {
                if !sv.alive {
                    continue;
                }
                if sv
                    .refs
                    .iter()
                    .any(|e| &e.to == target && e.kind != sace_model::EdgeKind::Unresolved)
                    || sv.parent_id.as_ref() == Some(target)
                {
                    out.insert(sv.symbol_id.clone());
                }
            }
            return out;
        }
        let Ok(val) = self.call(
            "impacted",
            SnapshotParams {
                snapshot,
                rest: json!({ "target": target }),
            },
        ) else {
            return BTreeSet::new();
        };
        val.get("impacted")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    fn known_validation_auxiliary_files(&self) -> Vec<String> {
        self.auxiliary_files
            .get()
            .unwrap_or(&self.declared_auxiliary_files)
            .clone()
    }

    fn validation_auxiliary_files(&self) -> Vec<String> {
        self.auxiliary_files
            .get_or_init(|| {
                // A stalled sidecar cannot hold up validation-input discovery indefinitely.
                // Keep the declared inputs if discovery is unavailable.
                match self.call_with_timeout(
                    "validation_auxiliary_files",
                    &json!({}),
                    self.probe_timeout,
                ) {
                    Ok(value) => serde_json::from_value(value)
                        .unwrap_or_else(|_| self.declared_auxiliary_files.clone()),
                    // Adapters without the probe answer `ok: false`: expected, stay silent.
                    Err(CallError::Adapter(_)) => self.declared_auxiliary_files.clone(),
                    Err(e) => {
                        eprintln!(
                            "sace-adapter-stdio: `{}` validation_auxiliary_files probe failed, using declared inputs: {}",
                            self.language,
                            e.into_message()
                        );
                        self.declared_auxiliary_files.clone()
                    }
                }
            })
            .clone()
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped_with_hints(
            overlay_snapshot,
            to_check,
            sace_engine::ValidationHints::default(),
        )
    }

    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: sace_engine::ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        let mut seeds = self.validation_seeds(overlay_snapshot, to_check);
        if let Some(changed) = &hints.changed_containers {
            seeds.extend(
                changed
                    .iter()
                    .filter(|cid| overlay_snapshot.containers.contains_key(*cid))
                    .cloned(),
            );
        }
        let sliced = Self::slice_closure(overlay_snapshot, &seeds);
        let to_check_vec: Vec<&String> = to_check.iter().collect();
        let mut rest = json!({ "to_check": to_check_vec });
        if let Value::Object(fields) = &mut rest {
            if hints.direct_packages_only {
                fields.insert("direct_packages_only".into(), Value::Bool(true));
            }
            if hints.advisory {
                fields.insert("advisory".into(), Value::Bool(true));
            }
            if hints.base_matches_checkout {
                fields.insert("base_matches_checkout".into(), Value::Bool(true));
            }
            if let Some(changed) = hints.changed_containers {
                let changed_vec: Vec<ContainerId> = changed.into_iter().collect();
                fields.insert("changed_containers".into(), json!(changed_vec));
            }
            if let Some(base_git_sha) = hints
                .base_git_sha
                .as_deref()
                .map(str::trim)
                .filter(|sha| !sha.is_empty())
            {
                fields.insert(
                    "base_git_sha".into(),
                    Value::String(base_git_sha.to_owned()),
                );
            }
            if hints.untracked_verified {
                fields.insert("untracked_verified".into(), Value::Bool(true));
            }
        }
        match self.call(
            "validate_scoped",
            SnapshotParams {
                snapshot: &sliced,
                rest,
            },
        ) {
            Ok(val) => {
                let diags: Vec<Diagnostic> = val
                    .get("diagnostics")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                if diags.is_empty() { Ok(()) } else { Err(diags) }
            }
            // Fail closed: an adapter error, a crashed / OOM-killed worker or a broken pipe is
            // NEVER read as "no diagnostics". The supervisor has already respawned the slot at
            // `generation + 1`, so a retried commit runs on a fresh, clean worker.
            Err(msg) => Err(vec![Diagnostic {
                symbol_id: "__adapter__".into(),
                line: 1,
                message: format!("validate_scoped failed closed: {msg}"),
                suggestion: Some("retry: the adapter worker was restarted".into()),
            }]),
        }
    }

    /// `validation_referenced_paths {snapshot, to_check}` -> `{paths}`, over the same closure
    /// slice `validate_scoped` sends. A sidecar without the method (`ok: false`, e.g. `ts` /
    /// `py` / `php` / `quint`) is remembered and never asked again; a crashed or garbled worker
    /// fails open to no paths (the validator then reads its checkout and fails closed when a
    /// referenced file is missing there).
    fn validation_referenced_paths(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> BTreeSet<String> {
        if self.referenced_paths_unsupported.load(Ordering::Acquire) {
            return BTreeSet::new();
        }
        let seeds = self.validation_seeds(snapshot, to_check);
        let sliced = Self::slice_closure(snapshot, &seeds);
        let to_check_vec: Vec<&String> = to_check.iter().collect();
        let params = SnapshotParams {
            snapshot: &sliced,
            rest: json!({ "to_check": to_check_vec }),
        };
        match self.supervised_call("validation_referenced_paths", &params, None) {
            Ok(val) => val
                .get("paths")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default(),
            Err(CallError::Adapter(_)) => {
                self.referenced_paths_unsupported
                    .store(true, Ordering::Release);
                BTreeSet::new()
            }
            Err(e) => {
                eprintln!(
                    "sace-adapter-stdio: `{}` validation_referenced_paths failed open (no referenced paths): {}",
                    self.language,
                    e.into_message()
                );
                BTreeSet::new()
            }
        }
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let sliced = Self::slice_for_project(snapshot, container_id);
        let val = self.call(
            "project_container",
            SnapshotParams {
                snapshot: &sliced,
                rest: json!({ "container_id": container_id }),
            },
        )?;
        serde_json::from_value(val).map_err(|e| format!("failed to decode projection: {e}"))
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
    ) -> Result<SymbolAnalysis, String> {
        #[derive(Deserialize)]
        struct Analysis {
            refs: Vec<DependencyEdge>,
            contract: Contract,
            /// Optional: adapters that do not report docs omit it (stored doc kept).
            #[serde(default)]
            doc: Option<String>,
        }
        let mut seeds = BTreeSet::new();
        seeds.insert(symbol.container_id.clone());
        let mut sliced = Self::slice_closure(overlay_snapshot, &seeds);
        // The engine's probe overlay already carries `symbol`: only copy when it does not.
        if sliced.symbols.get(&symbol.symbol_id) != Some(symbol) {
            sliced
                .to_mut()
                .symbols
                .insert(symbol.symbol_id.clone(), symbol.clone());
        }
        let val = self.call(
            "analyze_symbol",
            SnapshotParams {
                snapshot: &sliced,
                rest: json!({ "symbol_id": symbol.symbol_id }),
            },
        )?;
        // Fail closed: a reply without both fields must never be read as "no edges".
        let a: Analysis = serde_json::from_value(val).map_err(|e| {
            format!(
                "adapter `{}` returned an invalid analyze_symbol reply: {e}",
                self.language
            )
        })?;
        // Re-hash on our side so the contract hash always matches `Contract::new`.
        let contract = Contract::new(a.contract.language, a.contract.surface);
        Ok(SymbolAnalysis {
            refs: a.refs.into_iter().collect(),
            contract,
            doc: a.doc,
        })
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let val = self.call("parse_symbol", json!({ "body": body }))?;
        let mut parsed: ParsedSymbol = serde_json::from_value(val).map_err(|e| {
            format!(
                "adapter `{}` returned an invalid parse_symbol reply: {e}",
                self.language
            )
        })?;
        // Re-hash on our side so the contract hash always matches `Contract::new`.
        parsed.contract = parsed
            .contract
            .map(|c| Contract::new(c.language, c.surface));
        Ok(parsed)
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        Self::import_repo(self, repo_root)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let val = self.call(
            "import_files",
            json!({ "repo_root": repo_root, "files": rel_paths }),
        )?;
        serde_json::from_value(val).map_err(|e| format!("failed to decode imported files: {e}"))
    }

    /// The optional `parse_in_memory` method (`{ "path", "content" }` -> the partial snapshot
    /// `import_files` yields for a checkout holding only that file), so `write_file` never
    /// materializes a scratch checkout for a sidecar that parses in memory (`adapters/rs`, #279).
    ///
    /// A sidecar without the method (it answers `unknown method` / `method not found` /
    /// JSON-RPC `-32601`) is remembered and never asked again. Every miss, including a crash or
    /// an undecodable reply, is [`InMemoryParseError::RequiresDisk`]: the in-memory parse is only
    /// a fast path, and the scratch-root `import_files` stays authoritative (it reports the
    /// importer's own error), so no sidecar can make a write fail that the disk import accepts.
    fn parse_in_memory(&self, path: &str, content: &str) -> Result<Snapshot, InMemoryParseError> {
        if self.in_memory_parse_unsupported.load(Ordering::Acquire) {
            return Err(InMemoryParseError::RequiresDisk);
        }
        let params = json!({ "path": path, "content": content });
        let failure = match self.supervised_call("parse_in_memory", &params, None) {
            Ok(val) => match serde_json::from_value(val) {
                Ok(snapshot) => return Ok(snapshot),
                Err(e) => format!("undecodable snapshot: {e}"),
            },
            Err(CallError::Adapter(message)) if is_unknown_method(&message) => {
                self.in_memory_parse_unsupported
                    .store(true, Ordering::Release);
                return Err(InMemoryParseError::RequiresDisk);
            }
            Err(e) => e.into_message(),
        };
        eprintln!(
            "sace-adapter-stdio: `{}` parse_in_memory of `{path}` fell back to a scratch-root import: {failure}",
            self.language
        );
        Err(InMemoryParseError::RequiresDisk)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        self.conventions_for(symbol).is_public(symbol)
    }

    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        self.conventions_for(symbol).is_test(symbol)
    }

    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        self.conventions_for(symbol).skipped_test_markers(symbol)
    }

    fn test_probe_markers(&self) -> Vec<String> {
        conventions::for_language(&self.language).test_probe_markers()
    }

    fn rename_symbol_body(
        &self,
        _language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        let (rewritten, count) =
            Self::rename_symbol_body(self, body, old_name, new_name, is_definition)?;
        Ok((rewritten, usize::try_from(count).unwrap_or(usize::MAX)))
    }

    /// `plan_move_containers {snapshot, moves}`. The WHOLE snapshot is sent (never a closure
    /// slice): callers of a moved container are reverse dependencies anywhere in the repo.
    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[ContainerMoveRequest],
    ) -> Result<MovePlan, String> {
        let val = self.call(
            "plan_move_containers",
            SnapshotParams {
                snapshot,
                rest: json!({ "moves": moves }),
            },
        )?;
        serde_json::from_value(val).map_err(|e| {
            format!(
                "invalid plan_move_containers reply from `{}`: {e}",
                self.language
            )
        })
    }
}

/// `{ "snapshot": .., <rest> }` RPC params, serialized by reference: the (possibly
/// multi-megabyte) snapshot is written straight to the pipe, never cloned into a `Value`.
#[derive(Serialize)]
struct SnapshotParams<'a> {
    snapshot: &'a Snapshot,
    #[serde(flatten)]
    rest: Value,
}
