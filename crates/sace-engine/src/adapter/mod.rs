//! Formal `LanguageAdapter` trait & injectable deterministic `Clock` (SACE v3 §3).
//!
//! Mirrors the exact axiom boundary proven in `proofs/SACE/Adapter.lean`.

use sace_model::{
    AdapterAdvisory, Container, ContainerId, Contract, DependencyEdge, Diagnostic,
    ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod indexed_language;

/// Test a normalized path against the pinned source tree, including its directory prefixes.
pub type PinnedSourceLookup = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A pinned, Git-backed reconciliation. Adapters may ask for the source at the
/// baseline only while building their semantic cache for an existing database.
#[derive(Clone, Copy)]
pub struct IndexedImport<'a> {
    pub store: &'a dyn crate::ObjectStore,
    pub base_snapshot: &'a str,
    pub baseline: &'a dyn Fn() -> Result<IndexedImportBaseline, String>,
    pub target_root: &'a std::path::Path,
    pub target_path_exists: &'a PinnedSourceLookup,
    pub before_source: &'a str,
    pub target_source: &'a str,
    pub changed_paths: &'a BTreeSet<String>,
    pub removed_paths: &'a BTreeSet<String>,
    pub replaced_container_ids: &'a BTreeSet<ContainerId>,
    pub aliases: &'a BTreeMap<String, Vec<u8>>,
    pub excluded_bridge_languages: &'a BTreeSet<String>,
    pub trace: Option<&'a dyn Fn(&str)>,
}

#[derive(Debug)]
pub struct IndexedImportBaseline {
    pub root: std::path::PathBuf,
    pub aliases: BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Default)]
pub struct IndexedImportResult {
    pub semantics: Vec<IndexedImportSemantics>,
}

#[derive(Debug)]
pub struct IndexedImportSemantics {
    pub source: Option<String>,
    pub adapter: String,
    pub parent_source: Option<String>,
    pub entries: BTreeMap<String, Option<Vec<u8>>>,
    pub publication: IncrementalSemanticsPublication,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IncrementalSemanticsPublication {
    #[default]
    RequireIdentical,
    /// A delta over certified link-stable inputs can reuse a valid cache from another traversal
    /// of the same pinned source even when its retained source fragments differ.
    KeepExisting,
}

impl std::fmt::Debug for IndexedImport<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexedImport")
            .field("base_snapshot", &self.base_snapshot)
            .field("before_source", &self.before_source)
            .field("target_source", &self.target_source)
            .field("changed_paths", &self.changed_paths)
            .field("removed_paths", &self.removed_paths)
            .finish_non_exhaustive()
    }
}

/// Injectable deterministic clock (no `SystemTime::now()` inside `sace-engine`).
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Simple deterministic manual clock for simulations and tests.
#[derive(Debug, Default)]
pub struct SimClock {
    now: std::sync::atomic::AtomicU64,
}

impl SimClock {
    pub fn new(start_ms: u64) -> Self {
        Self {
            now: std::sync::atomic::AtomicU64::new(start_ms),
        }
    }

    pub fn advance(&self, delta_ms: u64) {
        self.now
            .fetch_add(delta_ms, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clock for SimClock {
    fn now_ms(&self) -> u64 {
        self.now.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Static soundness capability of a language adapter (§3.2).
/// Surgical-export policy of a language ([`LanguageAdapter::splice_policy`], #230).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplicePolicy {
    /// Splice the target projection's segments (`SymbolMap` entries) into the human file,
    /// copying every untouched segment's human bytes.
    #[default]
    MemberSplice,
    /// The adapter owns the separators between its segments: when the base projection is
    /// byte-identical to the human base file, write the whole target projection (reported as a
    /// full projection); otherwise fall back to [`SplicePolicy::MemberSplice`].
    WholeProjection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SoundnessMode {
    /// Scoped `validate_overlay` implies global compile-time soundness (TS strict, Go, Rust, Java).
    StaticSound,
    /// Static checks cover resolved edges; dynamic/unresolved edges are flagged explicitly (JS, Python).
    DynamicPartial,
}

/// Compatibility classification between two versions of a symbol's contract (§3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompatClass {
    Identical,
    Compatible,
    Breaking,
    Unknown,
}

/// Result of [`LanguageAdapter::parse_symbol`]: what an adapter extracts from ONE declaration's
/// source text, so `create_symbol` can fill `kind` / `namespace` / `display_name` / `visibility` /
/// `contract` exactly as a re-import of the projected file would.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedSymbol {
    /// `false` when `body` is not exactly one parseable declaration.
    pub ok: bool,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub contract: Option<Contract>,
    /// Cleaned doc comment / docstring of the declaration (`SymbolVersion::doc`), extracted with
    /// the same rule `import_repo` uses. `None` when the adapter does not report it.
    #[serde(default)]
    pub doc: Option<String>,
    /// Adapter-reported syntax error when `ok` is `false`.
    #[serde(default)]
    pub syntax_error: Option<SyntaxError>,
}

/// A syntax error reported by [`LanguageAdapter::parse_symbol`] (1-based line within the body).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxError {
    #[serde(default)]
    pub line: u32,
    #[serde(default)]
    pub message: String,
}

/// Every [`LanguageAdapter`] method, written ONCE (#296). The trait below and
/// [`delegate_language_adapter!`](crate::delegate_language_adapter) both expand this list, so a
/// wrapper built with that macro forwards a method added here at COMPILE time; a hand-written
/// wrapper would silently inherit the new method's default instead of its inner adapter's answer.
///
/// `$callback` receives `{ $args } required { .. } provided { .. }`: every required method
/// ends in `;`, every provided one has a default body, and every receiver is `&self`. Signature
/// types resolve against [`delegate_prelude`] at a delegation site, so keep them in it.
#[doc(hidden)]
#[macro_export]
macro_rules! __language_adapter_methods {
    ($callback:ident { $($args:tt)* }) => {
        // @sace-calls unsupported_capability
        // @sace-calls union_impacted
        $crate::$callback! {
            { $($args)* }
            required {
                /// Language identifier (e.g., `"typescript"`, `"go"`, `"python"`, `"mock"`).
                fn language(&self) -> &str;

                /// Whether this adapter provides sound static verification or dynamic/partial checking.
                fn soundness_mode(&self) -> SoundnessMode;

                /// Compute intra-scope derived contract updates triggered by `writes` (e.g. non-exported
                /// inferred return types in the same module).
                fn compute_derived_writes(&self, snapshot: &Snapshot, writes: &BTreeMap<SymbolId, SymbolVersion>) -> BTreeMap<SymbolId, SymbolVersion>;

                /// Classify contract compatibility between `old` and `new`.
                fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass;

                /// Exact reverse-impact query: every live symbol in `snapshot` whose validity can be
                /// invalidated when `target`'s public face changes (direct callers, structural parents/children,
                /// implicit interface/trait impls, derived contract consumers, cross-language consumers).
                fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId>;

                /// Scoped validation over `overlay_snapshot`: checks ONLY `to_check` symbols (never the
                /// whole repository). Must return `Err(diagnostics)` if any symbol in `to_check` violates
                /// type, shadowing, structural, derived-contract, or container-ordering rules.
                fn validate_scoped(&self, overlay_snapshot: &Snapshot, to_check: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>>;

                /// Pure deterministic one-way projection of a container into source files + `SymbolMap`.
                fn project_container(&self, snapshot: &Snapshot, container_id: &ContainerId) -> Result<ProjectedContainer, String>;
            }
            provided {
                /// [`Self::impacted`] over every target ([`union_impacted`]); routers answer it in one pass.
                fn impacted_many(&self, snapshot: &Snapshot, targets: &BTreeSet<SymbolId>) -> BTreeSet<SymbolId> { $crate::adapter::union_impacted(self, snapshot, targets) }
                /// [`Self::impacted_many`] answered in place on a polyglot `snapshot` ([`reverse_dependents`]).
                fn impacted_in_language(&self, _snapshot: &Snapshot, _language: &str, _targets: &BTreeSet<SymbolId>) -> Option<BTreeSet<SymbolId>> { None }

                /// Whether this language's import line may bind names it does not spell out.
                /// The engine handles generic asterisk patterns separately.
                fn is_wildcard_import_line(&self, _language: &str, _line: &str) -> bool { false }

                /// Repo-relative file names or path suffixes read as auxiliary validation inputs.
                /// An empty list preserves the normal language-only validation view.
                fn validation_auxiliary_files(&self) -> Vec<String> { Vec::new() }

                /// Auxiliary inputs already known without negotiating with a sidecar. Routers use
                /// this for languages that are not the direct targets of the operation.
                fn known_validation_auxiliary_files(&self) -> Vec<String> { self.validation_auxiliary_files() }

                /// Repo-relative paths of files in OTHER languages that the symbols under validation (and
                /// the rest of `snapshot` the validator compiles with them) read at compile time, e.g. Rust
                /// `include_str!` / `include_bytes!` / `include!` targets. The polyglot router projects each
                /// such SACE-tracked file through ITS OWN adapter and hands it to [`Self::validate_scoped`]
                /// as a synthetic `text` container ([`materialize_validation_inputs`]), so an asset created
                /// or edited only in SACE validates before it is exported. Over-reporting is harmless; the
                /// default reports nothing.
                fn validation_referenced_paths(
                    &self,
                    _snapshot: &Snapshot,
                    _to_check: &BTreeSet<SymbolId>,
                ) -> BTreeSet<String> {
                    BTreeSet::new()
                }

                /// [`Self::validate_scoped`] with trusted engine-computed [`ValidationHints`].
                ///
                /// Adapters that do not inspect hints inherit the default, which delegates verbatim to
                /// [`Self::validate_scoped`] (fail-closed).
                fn validate_scoped_with_hints(
                    &self,
                    overlay_snapshot: &Snapshot,
                    to_check: &BTreeSet<SymbolId>,
                    _hints: ValidationHints,
                ) -> Result<(), Vec<Diagnostic>> {
                    self.validate_scoped(overlay_snapshot, to_check)
                }

                /// Scoped spec/lint advisories over `to_check` symbols (#337), evaluated by
                /// `[[policy.adapter_rule]]` (`off` / `warn` / `error`). Hard syntax, type, and
                /// structural errors MUST stay in [`Self::validate_scoped`] so `enforcement = "off"`
                /// can never silence them (`proofs/SACE/PolicyGate.lean`).
                fn advisories_scoped(
                    &self,
                    _overlay_snapshot: &Snapshot,
                    _to_check: &BTreeSet<SymbolId>,
                ) -> Vec<AdapterAdvisory> {
                    Vec::new()
                }

                /// How surgical export (`sace-git::export_surgical`) writes a changed `language` container
                /// back over its human-authored file (#230). The default, [`SplicePolicy::MemberSplice`],
                /// splices the target projection's segments into the human file and keeps every untouched
                /// byte; an adapter whose segments own their separators (Markdown sections) opts into
                /// [`SplicePolicy::WholeProjection`]. Routers and wrappers forward it by language.
                fn splice_policy(&self, _language: &str) -> SplicePolicy {
                    SplicePolicy::MemberSplice
                }

                /// Re-extract `symbol`'s outgoing dependency edges (`refs`) and public `contract` from its
                /// current body (`resolve_and_extract` + `extract_contract`, spec §3.1), resolved against its
                /// container in `overlay_snapshot` (the tx base + every staged write, including `symbol` itself
                /// with its new body and its previous `refs`).
                ///
                /// `CommitEngine::stage_write` calls this on every staged body edit before rehashing, so the
                /// Phase 2 dependency guards and reverse-impact queries read edges and faces that match the body
                /// actually being committed (`proofs/SACE/Extract.lean`, `models/extract.qnt`). Must fail
                /// (`Err`) rather than guess: a dropped edge or stale contract is a soundness hole.
                ///
                /// The default keeps the stored values, which is correct ONLY for adapters whose `refs` and
                /// `contract` are not derived from the body.
                fn analyze_symbol(
                    &self,
                    _overlay_snapshot: &Snapshot,
                    symbol: &SymbolVersion,
                ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
                    Ok((symbol.refs.clone(), symbol.contract.clone()))
                }

                /// [`Self::analyze_symbol`] plus the symbol's `doc` re-extracted from its current body (the
                /// doc comment / docstring rule `import_repo` uses), so a body edit that adds, changes or
                /// removes a doc comment keeps `SymbolVersion::doc` (and the BM25 doc column) in sync.
                ///
                /// `doc: None` means "the adapter does not report docs": the stored `doc` is kept.
                /// `Some(String::new())` means the body has no doc comment and clears it. The default wraps
                /// [`Self::analyze_symbol`] with `doc: None`.
                fn analyze_symbol_with_doc(
                    &self,
                    overlay_snapshot: &Snapshot,
                    symbol: &SymbolVersion,
                ) -> Result<SymbolAnalysis, String> {
                    let (refs, contract) = self.analyze_symbol(overlay_snapshot, symbol)?;
                    Ok(SymbolAnalysis {
                        refs,
                        contract,
                        doc: None,
                    })
                }

                /// [`Self::analyze_symbol_with_doc`] for each of `symbols` against ONE overlay, in order, so
                /// per-call `O(overlay)` setup is paid once. Entries MUST equal the single calls. `None`:
                /// call it per symbol. Wrappers and routers forward it, or the batch is silently lost.
                fn analyze_symbols_with_doc(&self, _overlay_snapshot: &Snapshot, _symbols: &[&SymbolVersion]) -> Option<Vec<Result<SymbolAnalysis, String>>> { None }

                /// Parse ONE declaration's source text (`create_symbol`) into its kind, namespace, name,
                /// visibility and contract, using the same extraction rules as `import_repo`. The default
                /// reports the capability as unsupported; callers then require explicit metadata.
                fn parse_symbol(&self, _body: &str) -> Result<ParsedSymbol, String> {
                    $crate::adapter::unsupported_capability(self.language(), "parse_symbol")
                }

                /// [`Self::parse_symbol`] for a declaration destined for a container of `language`
                /// (`create_symbol` knows the target container). Multi-language routers dispatch on it; the
                /// default ignores `language`.
                fn parse_symbol_in_language(
                    &self,
                    _language: &str,
                    body: &str,
                ) -> Result<ParsedSymbol, String> {
                    self.parse_symbol(body)
                }

                /// One-time import of a whole repository on disk. The default reports it as unsupported.
                fn import_repo(&self, _repo_root: &str) -> Result<Snapshot, String> {
                    $crate::adapter::unsupported_capability(self.language(), "import_repo")
                }

                /// Language of a new container at relative `path` (e.g. by file extension), when this adapter
                /// can tell. `None` means "use [`Self::language`]".
                fn language_for_path(&self, _path: &str) -> Option<String> {
                    None
                }

                /// Final form of an explicitly overridden contract (`contract_surface`) for `symbol`. The
                /// default keeps the override verbatim; the polyglot router appends the cross-language schema
                /// of contract-tagged symbols so an override can never hide a wire-shape change from the
                /// engine's face-based guards.
                fn finalize_contract(&self, _symbol: &SymbolVersion, contract: &Contract) -> Contract {
                    contract.clone()
                }

                /// Body substrings whose matching live symbols must be part of the analysis / validation
                /// slice of `symbol` even though no stored edge leads to them yet (e.g. the producer of a
                /// cross-language contract a brand-new consumer binds to). `CommitEngine` resolves them with
                /// `ObjectStore::grep_in_snapshot` and adds their containers to the closure seeds.
                fn analysis_seed_patterns(&self, _symbol: &SymbolVersion) -> Vec<String> {
                    Vec::new()
                }

                /// Additional inputs for a symbol's file-local analysis and advisory validation.
                /// Adapters opt in only if they can work with local members, direct dependency containers,
                /// and the named inputs below. Commit-time analysis and validation use the full closure.
                fn local_analysis(
                    &self,
                    _symbol: &SymbolVersion,
                    _container: &Container,
                ) -> Option<LocalAnalysis> {
                    None
                }

                /// Module specifiers (import sources, e.g. `node:util` or `lodash/fp`) that `symbol`'s
                /// body requests, for languages whose imports are symbols rather than container
                /// `external_imports`. Repository `forbid_import` rules match them like container import
                /// lines, at stage time and again at commit. Over-reporting only makes the policy stricter;
                /// the default reports nothing.
                fn module_requests(&self, _symbol: &SymbolVersion) -> Vec<String> {
                    Vec::new()
                }

                /// Finish a partial import (`import_files`) against the full `context` snapshot it will be
                /// merged into, e.g. re-link edges that point outside the partial. Default: nothing to do.
                fn link_partial_import(
                    &self,
                    _context: &Snapshot,
                    _partial: &mut Snapshot,
                ) -> Result<(), String> {
                    Ok(())
                }

                /// Import with snapshot-relative links captured by the host. The context
                /// can cross adapter worker threads without consulting the working directory.
                fn import_with_source_aliases(
                    &self,
                    repo_root: &str,
                    paths: Option<&[String]>,
                    _aliases: &BTreeMap<String, Vec<u8>>,
                ) -> Result<Snapshot, String> {
                    match paths {
                        Some(paths) => self.import_files(repo_root, paths),
                        None => self.import_repo(repo_root),
                    }
                }

                /// Reconcile adapter links using only indexed records and explicit affected
                /// sources. A returned snapshot can include extra relinked existing records.
                /// `None` leaves the existing reconciliation path available to the caller.
                fn reconcile_indexed_import(
                    &self,
                    _input: &IndexedImport<'_>,
                    _partial: &mut Snapshot,
                ) -> Result<Option<IndexedImportResult>, String> {
                    Ok(None)
                }

                /// Whether this adapter can import changed files and reconcile indexed links using
                /// a pinned checkout containing only those files and its declared auxiliary files.
                /// The default requires a complete checkout.
                fn supports_sparse_indexed_import(&self) -> bool {
                    false
                }

                /// An unchanged file needed on disk during sparse import or indexed linking.
                /// The host also supplies source policy files and pinned path/alias metadata.
                fn sparse_indexed_import_auxiliary_file(&self, _path: &str) -> bool {
                    false
                }

                /// Every native import link for this adapter is determined within its own file.
                /// The router still reconciles any cross-language links separately.
                fn import_links_are_file_local(&self) -> bool {
                    false
                }

                /// Whether a path is an input to resolution outside its own container.
                fn is_import_resolution_input(&self, _path: &str) -> bool {
                    false
                }

                /// Certify that replacing these same-path containers leaves all dependency
                /// resolution inputs unchanged. On success, restore the existing link data in
                /// `partial`. An adapter that cannot prove locality must decline.
                fn preserve_import_links(
                    &self,
                    _previous: &Snapshot,
                    _partial: &mut Snapshot,
                ) -> Result<bool, String> {
                    Ok(false)
                }

                /// Finish a partial import with the same checkout used by `import_files`.
                /// Adapters that resolve from the snapshot alone can use `link_partial_import`.
                fn link_partial_import_at(
                    &self,
                    context: &Snapshot,
                    partial: &mut Snapshot,
                    _repo_root: Option<&std::path::Path>,
                ) -> Result<(), String> {
                    self.link_partial_import(context, partial)
                }

                /// Incremental import (`git_bridge::sync_from_git`): parse ONLY `rel_paths` (relative to
                /// `repo_root`) and return a partial `Snapshot` holding just their containers + symbols, with
                /// ids identical to a full import of the same root. Adapters without incremental import keep
                /// this default and `sync_from_git` reports it as unsupported.
                fn import_files(&self, _repo_root: &str, _rel_paths: &[String]) -> Result<Snapshot, String> {
                    $crate::adapter::unsupported_capability(self.language(), "incremental import_files")
                }

                /// Cheap, conservative body filter for move advisories that may not name
                /// a moved module. The planner verifies any matches with its normal parser.
                fn move_advisory_candidate(&self, _language: &str) -> Option<fn(&str) -> bool> { None }

                /// Plan a bulk move of containers (files) to new paths, `moves` applied together as ONE
                /// atomic refactoring over `snapshot` (the tx base + everything staged): the adapter derives
                /// each moved container's new header (e.g. its namespace), every caller's rewritten imports
                /// and bodies, and advisory reports (non-container file edits, dynamic-string and runtime
                /// persistence warnings). Pure: nothing is staged here; `move_containers` stages the plan.
                /// The default reports the capability as unsupported.
                fn plan_move_containers(
                    &self,
                    _snapshot: &Snapshot,
                    _moves: &[ContainerMoveRequest],
                ) -> Result<MovePlan, String> {
                    $crate::adapter::unsupported_capability(self.language(), "plan_move_containers")
                }

                /// Language-aware identifier rename of `old_name` -> `new_name` inside one symbol body.
                ///
                /// Adapters with a real parser/AST (TypeScript compiler API, Python `tokenize`, Rust
                /// `proc_macro2`) override this to preserve member names, object keys, JSX attributes, and
                /// shadowed local bindings. The default falls back to [`$crate::rename::rename_identifier_in_code`].
                fn rename_symbol_body(
                    &self,
                    language: &str,
                    body: &str,
                    old_name: &str,
                    new_name: &str,
                    _is_definition: bool,
                ) -> Result<(String, usize), String> {
                    Ok($crate::rename::rename_identifier_in_code(
                        language, body, old_name, new_name,
                    ))
                }

                /// Parse ONE file held in memory (`content` as repo-relative `path`) into the same partial
                /// `Snapshot` (containers, symbols and ids) that [`Self::import_files`] returns for a root
                /// holding only that file. `write_file` / `create_symbol` use it to derive importer-assigned
                /// ids and metadata without a scratch-directory round trip.
                ///
                /// The default reports [`InMemoryParseError::RequiresDisk`]: callers then write the file to
                /// a scratch root and call [`Self::import_files`]. Only adapters that genuinely need files on
                /// disk (external sidecars) keep it; wrappers must forward it.
                fn parse_in_memory(&self, _path: &str, _content: &str) -> Result<Snapshot, InMemoryParseError> {
                    Err(InMemoryParseError::RequiresDisk)
                }

                /// Whether `symbol` is visible outside its module / package in its language (an exported or
                /// public declaration). Drives informational `sibling_additions` / `branch_additions`.
                ///
                /// The default is `false`: visibility vocabularies are language-specific, so only the
                /// adapter that emitted `symbol.visibility` can tell (see [`visibility_is_one_of`]).
                fn is_public(&self, _symbol: &SymbolVersion) -> bool { false }
                /// Whether `symbol` is a test (or test-only code) by its language's own conventions.
                fn is_test(&self, _symbol: &SymbolVersion) -> bool { false }
                /// Number of test-disabling markers in `symbol`'s body (`deny_test_weakening`).
                fn skipped_test_markers(&self, _symbol: &SymbolVersion) -> usize { 0 }
                /// Whether `symbol` carries at least one test-disabling marker.
                fn has_skipped_test(&self, symbol: &SymbolVersion) -> bool { self.skipped_test_markers(symbol) > 0 }
                /// Body substrings that every test symbol of this adapter's languages contains.
                fn test_probe_markers(&self) -> Vec<String> { Vec::new() }
                /// Committed `main` definition / references (declarations excluded) at `(line, character)`; `None`: no oracle (references at line 0 only ask if one exists).
                fn resolve_definition_on_main(&self, _language: &str, _container_path: &str, _line_1_based: usize, _character_0_based: usize) -> Option<(String, usize)> { None }
                fn resolve_references_on_main(&self, _language: &str, _container_path: &str, _line_1_based: usize, _character_0_based: usize) -> Option<Vec<(String, usize)>> { None }
                /// Package scope check: may an `UnresolvedMemberCall` at `caller_path` target `target_path`?
                fn unresolved_member_call_scope_compatible(&self, _language: &str, _target_path: &str, _caller_path: &str, _read_file: &mut dyn FnMut(&str) -> Option<String>) -> bool { true }
            }
        }
    };
}

/// The default `impacted_many`: the union of `impacted` over `targets`, each without itself.
/// Callers with more than one target use `impacted_many`, which routers and wrappers answer from
/// one view per language, never one snapshot copy per target.
pub(crate) fn union_impacted<A: LanguageAdapter + ?Sized>(
    adapter: &A,
    snapshot: &Snapshot,
    targets: &BTreeSet<SymbolId>,
) -> BTreeSet<SymbolId> {
    targets
        .iter()
        .flat_map(|target| {
            let mut dependents = adapter.impacted(snapshot, target);
            dependents.remove(target);
            dependents
        })
        .collect()
}

/// The default of an optional adapter capability.
pub(crate) fn unsupported_capability<T>(language: &str, capability: &str) -> Result<T, String> {
    Err(format!(
        "adapter `{language}` does not support {capability}"
    ))
}

/// Emits the [`__language_adapter_methods!`] list verbatim as the trait's items.
#[doc(hidden)]
#[macro_export]
macro_rules! __language_adapter_trait_items {
    ({} required { $($required:tt)* } provided { $($provided:tt)* }) => {
        $($required)*
        $($provided)*
    };
}

/// The pluggable `LanguageAdapter` contract (§3.1–§3.2).
///
/// Any language (TypeScript, JavaScript, Go, Python, Java/Kotlin/C#, Rust, or cross-language
/// schema adapters) implements this trait. If it satisfies the Locality & Reverse-Impact axioms
/// from `proofs/SACE/Adapter.lean`, it inherits the Lean 4 global soundness proofs automatically.
///
/// The methods are declared through [`__language_adapter_methods!`](crate::__language_adapter_methods)
/// (see its docs): a wrapper adapter implements this trait with
/// [`delegate_language_adapter!`](crate::delegate_language_adapter), never by hand.
pub trait LanguageAdapter: Send + Sync {
    crate::__language_adapter_methods!(__language_adapter_trait_items {});
}

/// The types [`LanguageAdapter`] signatures name, imported by every
/// [`delegate_language_adapter!`](crate::delegate_language_adapter) expansion.
#[doc(hidden)]
pub mod delegate_prelude {
    pub use super::{
        CompatClass, ContainerMoveRequest, InMemoryParseError, IndexedImport, IndexedImportResult,
        LocalAnalysis, MovePlan, ParsedSymbol, SoundnessMode, SplicePolicy, SymbolAnalysis,
        ValidationHints,
    };
    pub use sace_model::{
        AdapterAdvisory, Container, ContainerId, Contract, DependencyEdge, Diagnostic,
        ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
    };
    pub use std::collections::{BTreeMap, BTreeSet};
}

/// Implement [`LanguageAdapter`] for a WRAPPER type by forwarding every method to an inner
/// adapter, except the methods written out after the header, which replace their forwarders:
///
/// ```ignore
/// sace_engine::delegate_language_adapter! {
///     impl LanguageAdapter for Slot => |this| this.current();
///     fn language(&self) -> &str {
///         self.label
///     }
/// }
/// ```
///
/// `|this| expr` names the inner adapter (any expression whose methods are the trait's, e.g. a
/// `&dyn LanguageAdapter` or an `Arc<dyn LanguageAdapter>`). The forwarders are generated from
/// the trait's single method list, so a method added to [`LanguageAdapter`] is forwarded by
/// every wrapper without touching it, and a wrapper can never fall back to a default body.
///
/// Invoke it at module level: the impl lives in a child module that sees the wrapper type, its
/// fields and the caller's imports through `use super::*`.
#[macro_export]
macro_rules! delegate_language_adapter {
    (
        impl LanguageAdapter for $ty:ty => |$this:ident| $inner:expr;
        $( $(#[$attr:meta])* fn $name:ident $args:tt $(-> $ret:ty)? $body:block )*
    ) => {
        $crate::__language_adapter_methods!(__delegate_language_adapter {
            $ty, $this, $inner, [$($name)*],
            { $( $(#[$attr])* fn $name $args $(-> $ret)? $body )* }
        });
    };
}

/// [`delegate_language_adapter!`] over the method list (see [`__language_adapter_methods!`]).
#[doc(hidden)]
#[macro_export]
macro_rules! __delegate_language_adapter {
    (
        { $ty:ty, $this:ident, $inner:expr, $overridden:tt, { $($overrides:tt)* } }
        required { $(
            $(#[$rmeta:meta])*
            fn $rname:ident(&self $(, $rarg:ident: $rty:ty)* $(,)?) $(-> $rret:ty)?;
        )* }
        provided { $(
            $(#[$pmeta:meta])*
            fn $pname:ident(&self $(, $parg:ident: $pty:ty)* $(,)?) $(-> $pret:ty)? $pbody:block
        )* }
    ) => {
        // A child module sees the caller's names through `use super::*` (so overrides and `$ty`
        // resolve exactly as at the call site, and the caller's imports count as used) plus the
        // trait's signature types; the anonymous const keeps the module name unique.
        const _: () = {
            mod __sace_delegated {
                use super::*;
                use $crate::adapter::delegate_prelude::*;
                $crate::__delegate_unless_overridden!($overridden);
                impl $crate::LanguageAdapter for $ty {
                    $($overrides)*
                    $( __sace_unless_overridden! { $rname
                        fn $rname(&self $(, $rarg: $rty)*) $(-> $rret)? {
                            let $this = self;
                            ($inner).$rname($($rarg),*)
                        }
                    } )*
                    $( __sace_unless_overridden! { $pname
                        fn $pname(&self $(, $parg: $pty)*) $(-> $pret)? {
                            let $this = self;
                            ($inner).$pname($($parg),*)
                        }
                    } )*
                }
            }
        };
    };
}

/// Defines `__sace_unless_overridden! { name item.. }`, which drops `item..` when `name` is one of
/// `[$overridden]` and emits it otherwise (a delegating impl writes an override OR a forwarder).
#[doc(hidden)]
#[macro_export]
macro_rules! __delegate_unless_overridden {
    ([$($overridden:ident)*]) => {
        $crate::__with_dollar! {
            ($d:tt) => {
                macro_rules! __sace_unless_overridden {
                    $( ($overridden $d($d item:tt)*) => {}; )*
                    ($d name:ident $d($d item:tt)*) => { $d($d item)* };
                }
            }
        }
    };
}

/// Expands `$body` (the arms of a one-off macro) with `$d` bound to a literal `$`, so a macro can
/// define a macro with its own repetitions.
#[doc(hidden)]
#[macro_export]
macro_rules! __with_dollar {
    ($($body:tt)*) => {
        macro_rules! __sace_with_dollar { $($body)* }
        __sace_with_dollar!($);
    };
}

/// Why [`LanguageAdapter::parse_in_memory`] produced no snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InMemoryParseError {
    /// The adapter only parses files on disk: write the file to a scratch root and call
    /// [`LanguageAdapter::import_files`] instead.
    RequiresDisk,
    /// The adapter parsed the content and failed (the message `import_files` would report).
    Failed(String),
}

impl std::fmt::Display for InMemoryParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequiresDisk => f.write_str("the adapter parses files on disk only"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl From<String> for InMemoryParseError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Whether `visibility` (trimmed) equals one of `public`, ignoring ASCII case. A
/// language-agnostic helper for [`LanguageAdapter::is_public`]: each adapter passes its own
/// vocabulary.
#[must_use]
pub fn visibility_is_one_of(visibility: &str, public: &[&str]) -> bool {
    let visibility = visibility.trim();
    public
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(visibility))
}

/// Total number of (possibly overlapping-start) occurrences of each of `markers` in `body`. A
/// language-agnostic helper for [`LanguageAdapter::skipped_test_markers`].
#[must_use]
pub fn count_markers(body: &str, markers: &[&str]) -> usize {
    markers
        .iter()
        .filter(|marker| !marker.is_empty())
        .map(|marker| body.matches(marker).count())
        .sum()
}

mod reverse;
mod validation;

pub use reverse::reverse_dependents;

pub use validation::{
    ContainerMoveRequest, ContainerRename, DynamicStringWarning, ExternalFileEdit, FileRewrite,
    LocalAnalysis, MovePlan, RuntimePersistenceWarning, SymbolAnalysis, SymbolRewrite,
    VALIDATION_INPUT_KIND, ValidationHints, inject_referenced_validation_inputs,
    matches_validation_auxiliary_file, materialize_validation_inputs, normalize_validation_path,
    plan_verbatim_moves,
};

/// Language-neutral mock adapter for engine unit tests of the structured capability hooks: its
/// "language" declares `public` visibilities, a `test_marker` prefix that makes a body a test,
/// and a `skip_marker` counted by [`LanguageAdapter::skipped_test_markers`].
#[cfg(test)]
pub(crate) mod test_support;
