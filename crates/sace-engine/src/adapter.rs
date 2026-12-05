//! Formal `LanguageAdapter` trait & injectable deterministic `Clock` (SACE v3 §3).
//!
//! Mirrors the exact axiom boundary proven in `proofs/SACE/Adapter.lean`.

use sace_model::{
    AdapterAdvisory, Container, ContainerId, Contract, DependencyEdge, Diagnostic,
    ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
        $crate::$callback! {
            { $($args)* }
            required {
                /// Language identifier (e.g., `"typescript"`, `"go"`, `"python"`, `"mock"`).
                fn language(&self) -> &str;

                /// Whether this adapter provides sound static verification or dynamic/partial checking.
                fn soundness_mode(&self) -> SoundnessMode;

                /// Compute intra-scope derived contract updates triggered by `writes` (e.g. non-exported
                /// inferred return types in the same module).
                fn compute_derived_writes(
                    &self,
                    snapshot: &Snapshot,
                    writes: &BTreeMap<SymbolId, SymbolVersion>,
                ) -> BTreeMap<SymbolId, SymbolVersion>;

                /// Classify contract compatibility between `old` and `new`.
                fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass;

                /// Exact reverse-impact query: every live symbol in `snapshot` whose validity can be
                /// invalidated when `target`'s public face changes (direct callers, structural parents/children,
                /// implicit interface/trait impls, derived contract consumers, cross-language consumers).
                fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId>;

                /// Scoped validation over `overlay_snapshot`: checks ONLY `to_check` symbols (never the
                /// whole repository). Must return `Err(diagnostics)` if any symbol in `to_check` violates
                /// type, shadowing, structural, derived-contract, or container-ordering rules.
                fn validate_scoped(
                    &self,
                    overlay_snapshot: &Snapshot,
                    to_check: &BTreeSet<SymbolId>,
                ) -> Result<(), Vec<Diagnostic>>;

                /// Pure deterministic one-way projection of a container into source files + `SymbolMap`.
                fn project_container(
                    &self,
                    snapshot: &Snapshot,
                    container_id: &ContainerId,
                ) -> Result<ProjectedContainer, String>;
            }
            provided {
                /// Whether this language's import line may bind names it does not spell out.
                /// The engine handles generic asterisk patterns separately.
                fn is_wildcard_import_line(&self, _language: &str, _line: &str) -> bool {
                    false
                }

                /// Repo-relative file names or path suffixes read as auxiliary validation inputs.
                /// An empty list preserves the normal language-only validation view.
                fn validation_auxiliary_files(&self) -> Vec<String> {
                    Vec::new()
                }

                /// Auxiliary inputs already known without negotiating with a sidecar. Routers use
                /// this for languages that are not the direct targets of the operation.
                fn known_validation_auxiliary_files(&self) -> Vec<String> {
                    self.validation_auxiliary_files()
                }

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

                /// Parse ONE declaration's source text (`create_symbol`) into its kind, namespace, name,
                /// visibility and contract, using the same extraction rules as `import_repo`. The default
                /// reports the capability as unsupported; callers then require explicit metadata.
                fn parse_symbol(&self, _body: &str) -> Result<ParsedSymbol, String> {
                    Err(format!(
                        "adapter `{}` does not support parse_symbol",
                        self.language()
                    ))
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
                    Err(format!(
                        "adapter `{}` does not support import_repo",
                        self.language()
                    ))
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
                    Err(format!(
                        "adapter `{}` does not support incremental import_files",
                        self.language()
                    ))
                }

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
                    Err(format!(
                        "adapter `{}` does not support plan_move_containers",
                        self.language()
                    ))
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
                fn is_public(&self, _symbol: &SymbolVersion) -> bool {
                    false
                }

                /// Whether `symbol` is a test (or test-only code) by its language's own conventions, e.g.
                /// a test attribute or a test-framework call. Runner/file conventions (test directories,
                /// `*_test` files) are layered on top by callers. The default recognizes nothing.
                fn is_test(&self, _symbol: &SymbolVersion) -> bool {
                    false
                }

                /// Number of test-disabling markers (skip / ignore / expected-failure annotations) in
                /// `symbol`'s body. `deny_test_weakening` rejects an edit that raises it. The default is `0`.
                fn skipped_test_markers(&self, _symbol: &SymbolVersion) -> usize {
                    0
                }

                /// Whether `symbol` carries at least one test-disabling marker
                /// ([`Self::skipped_test_markers`] `> 0`).
                fn has_skipped_test(&self, symbol: &SymbolVersion) -> bool {
                    self.skipped_test_markers(symbol) > 0
                }

                /// Body substrings that every test symbol of this adapter's languages contains at least one
                /// of. Impact selection greps a snapshot for them to decide whether it holds any test at
                /// all; under-reporting can only make that probe miss tests. The default reports none.
                fn test_probe_markers(&self) -> Vec<String> {
                    Vec::new()
                }
            }
        }
    };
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
        CompatClass, ContainerMoveRequest, InMemoryParseError, LocalAnalysis, MovePlan,
        ParsedSymbol, SoundnessMode, SplicePolicy, SymbolAnalysis, ValidationHints,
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

/// Trusted caller hints for [`LanguageAdapter::validate_scoped_with_hints`].
///
/// Defaults to the strictest, fail-closed setting (`direct_packages_only: false`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidationHints {
    /// True ONLY when engine Phase 1 verified that every written symbol existed alive at the
    /// check base with an identical public face/contract, no container or order operations
    /// occurred, no derived writes were produced, and `to_check` contains no reverse-impacted
    /// dependents. Adapters may still fail closed to wider validation whenever language-specific
    /// semantics require it.
    pub direct_packages_only: bool,
    /// True when the caller only REPORTS the result as advisory diagnostics and the finished
    /// tx is validated again, without this flag, at commit (#281): interactive staging,
    /// `rebase_tx` and the one `validate_staged` check of a multi-step tool. Adapters may then
    /// narrow the check to what an interactive agent needs (e.g. skip reverse dependents of an
    /// edit invisible to other packages) instead of running the commit-time check on every
    /// keystroke. Never set for `commit` or `preview_tx` (#296): `would_commit` must predict
    /// the commit, so it runs the commit's full check.
    pub advisory: bool,
    /// The caller verified the base snapshot matches the clean checkout used by the
    /// adapter, and the checkout stays stable throughout validation.
    pub base_matches_checkout: bool,
    /// With `base_matches_checkout`, every container outside this set is unchanged
    /// relative to the checkout, including its projected bytes and path. Include
    /// deleted containers. If an old path cannot be represented by the overlay,
    /// leave this unset. `None` requires the full overlay.
    pub changed_containers: Option<BTreeSet<ContainerId>>,
}

impl ValidationHints {
    /// The hints of an advisory (interactive, re-validated at commit) check.
    pub const ADVISORY: Self = Self {
        direct_packages_only: false,
        advisory: true,
        base_matches_checkout: false,
        changed_containers: None,
    };
}

/// Repository inputs needed in addition to local members and their existing references.
#[derive(Debug, Default)]
pub struct LocalAnalysis {
    /// Explicit paths or directory prefixes referenced by the symbol.
    pub paths: BTreeSet<String>,
    /// Unqualified or qualified declaration names referenced by the symbol.
    pub names: BTreeSet<String>,
}

/// Result of [`LanguageAdapter::analyze_symbol_with_doc`]: everything an adapter re-extracts from
/// ONE symbol's current body before `CommitEngine::stage_write` rehashes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolAnalysis {
    /// Outgoing dependency edges resolved against the symbol's container.
    pub refs: BTreeSet<DependencyEdge>,
    /// Public contract (face) of the new body.
    pub contract: Contract,
    /// Cleaned doc comment / docstring of the new body (`SymbolVersion::doc`). `None` keeps the
    /// stored doc (adapter does not report docs); `Some("")` clears it (doc comment removed).
    #[serde(default)]
    pub doc: Option<String>,
}

/// One `from_path -> to_path` request of [`LanguageAdapter::plan_move_containers`]. An adapter
/// may also accept a directory prefix as `from_path` and expand it to every container under it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerMoveRequest {
    pub from_path: String,
    pub to_path: String,
}

/// A new body for one existing symbol, part of a [`MovePlan`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolRewrite {
    pub symbol_id: SymbolId,
    pub body: String,
}

/// A container that moves from `from_path` to `to_path` (every live member moves with it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerRename {
    pub from_path: String,
    pub to_path: String,
    /// New header / import lines of the moved container; `None` keeps the old ones.
    #[serde(default)]
    pub external_imports: Option<Vec<String>>,
    /// Members whose bodies change with the move (e.g. fully-qualified self references).
    #[serde(default)]
    pub symbol_rewrites: Vec<SymbolRewrite>,
}

/// A container that stays where it is but whose imports and / or bodies follow the move.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRewrite {
    pub path: String,
    /// New header / import lines; `None` keeps the current ones.
    #[serde(default)]
    pub external_imports: Option<Vec<String>>,
    #[serde(default)]
    pub symbol_rewrites: Vec<SymbolRewrite>,
}

/// Advisory edit of a file that is NOT a container (templates, configs the adapter does not
/// import): reported, never staged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalFileEdit {
    pub path: String,
    #[serde(default)]
    pub line: u32,
    #[serde(default)]
    pub before: String,
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub reason: String,
}

/// A string built at runtime that may still name a moved declaration (not rewritable statically).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicStringWarning {
    pub path: String,
    #[serde(default)]
    pub line: u32,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub reason: String,
}

/// A moved declaration whose old name may be persisted outside the code (database columns,
/// queued payloads, caches), so the move needs a data-level follow-up.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimePersistenceWarning {
    pub symbol: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub suggestion: String,
}

/// Result of [`LanguageAdapter::plan_move_containers`]: everything a bulk container move stages
/// (`container_renames`, `file_rewrites`) plus advisory reports the agent must review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovePlan {
    #[serde(default)]
    pub container_renames: Vec<ContainerRename>,
    #[serde(default)]
    pub file_rewrites: Vec<FileRewrite>,
    /// New display names for rewritten declarations whose names follow a file move.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub symbol_names: BTreeMap<SymbolId, String>,
    #[serde(default, alias = "blade_edits")]
    pub external_file_edits: Vec<ExternalFileEdit>,
    #[serde(default)]
    pub dynamic_string_warnings: Vec<DynamicStringWarning>,
    #[serde(default)]
    pub runtime_persistence_warnings: Vec<RuntimePersistenceWarning>,
}

/// Match a repo-relative suffix on component boundaries. A single `*` in the
/// last component matches any number of characters within that component.
pub fn matches_validation_auxiliary_file(path: &str, files: &[String]) -> bool {
    files.iter().any(|file| {
        let Some((prefix, suffix)) = file.split_once('*') else {
            return path == file
                || path
                    .strip_suffix(file)
                    .is_some_and(|before| before.ends_with('/'));
        };
        if suffix.contains(['/', '*']) {
            return false;
        }
        std::iter::once(path)
            .chain(path.match_indices('/').map(|(index, _)| &path[index + 1..]))
            .any(|candidate| {
                candidate
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.strip_suffix(suffix))
                    .is_some_and(|matched| !matched.contains('/'))
            })
    })
}

/// Container `kind` of a synthetic validation input (see [`materialize_validation_inputs`]).
pub const VALIDATION_INPUT_KIND: &str = "validation_input";

/// Normalize a repo-relative path a validator reported
/// ([`LanguageAdapter::validation_referenced_paths`]): `\` becomes `/`, empty and `.` components
/// are dropped and `..` pops one component. `None` for an absolute path or one that escapes the
/// repository root, so a validator can never pull a file from outside the repo into its view.
pub fn normalize_validation_path(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Materialize the `candidates` containers of `source` into `view` as compile-time validation
/// inputs. Each is projected through `project` (its OWN adapter, so a multi-symbol CSS / HTML /
/// JSON / Markdown container becomes its exact file text) and replaces whatever `view` held
/// under that container id with ONE synthetic `text` container (kind [`VALIDATION_INPUT_KIND`])
/// holding ONE live `verbatim_file` symbol whose body is the projected text (`sym_ver = 1`, so
/// closure slicing keeps it). A candidate that already is such an input is copied as is.
///
/// A candidate without a live symbol (a deleted file) is left out: the validator then reads its
/// own checkout and fails closed when the file is missing there too. A candidate that cannot be
/// projected yields a diagnostic instead, since validating against a stale on-disk copy would
/// be unsound.
pub fn materialize_validation_inputs(
    view: &mut Snapshot,
    source: &Snapshot,
    candidates: &[ContainerId],
    project: &dyn Fn(&ContainerId) -> Result<ProjectedContainer, String>,
) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    for cid in candidates {
        let Some(ctr) = source.containers.get(cid) else {
            continue;
        };
        let members: Vec<&SymbolVersion> = source
            .symbols
            .values()
            .filter(|sv| sv.container_id == *cid)
            .collect();
        if ctr.kind == VALIDATION_INPUT_KIND {
            view.containers.insert(cid.clone(), ctr.clone());
            view.symbols.extend(
                members
                    .into_iter()
                    .map(|sv| (sv.symbol_id.clone(), sv.clone())),
            );
            continue;
        }
        let Some(live) = members.iter().find(|sv| sv.alive) else {
            continue;
        };
        let text = project(cid).and_then(|projected| {
            let mut files = projected.files;
            match files.remove(&ctr.path_meta) {
                Some(text) => Ok(text),
                None if files.len() == 1 => files.into_values().next().ok_or_else(String::new),
                None => Err(format!("its projection has no file `{}`", ctr.path_meta)),
            }
        });
        let text = match text {
            Ok(text) => text,
            Err(e) => {
                diags.push(Diagnostic {
                    symbol_id: live.symbol_id.clone(),
                    line: 1,
                    message: format!(
                        "`{}` ({}) is read by the validator at compile time but could not be projected: {e} (fail-closed)",
                        ctr.path_meta, ctr.language
                    ),
                    suggestion: None,
                });
                continue;
            }
        };
        let sid = format!("{cid}::validation_input");
        view.symbols.retain(|_, sv| sv.container_id != *cid);
        let mut container = Container::new(
            cid.clone(),
            "text",
            VALIDATION_INPUT_KIND,
            ctr.path_meta.clone(),
            false,
        );
        container.members = vec![sid.clone()];
        container.rehash();
        let mut sv = SymbolVersion {
            symbol_id: sid.clone(),
            alive: true,
            language: "text".into(),
            kind: "verbatim_file".into(),
            display_name: ctr.path_meta.clone(),
            namespace: "value".into(),
            container_id: cid.clone(),
            parent_id: None,
            visibility: "private".into(),
            body: text,
            doc: String::new(),
            contract: Contract::new("text", ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 1,
            source_line: None,
        };
        sv.rehash();
        view.containers.insert(cid.clone(), container);
        view.symbols.insert(sid, sv);
    }
    diags
}

/// Add to `view` (what `validator` checks `ids` against) every container of `source` that
/// `eligible` admits and that `validator` reads at compile time
/// ([`LanguageAdapter::validation_referenced_paths`] over `view`, e.g. Rust `include_str!`
/// targets), each projected through `project` by [`materialize_validation_inputs`]. The one
/// implementation behind the router (files of other routes) and wrapping adapters such as the
/// Markdown overlay (files the router never sees). `validator` is asked only when some
/// container is eligible, so a single-language snapshot never pays a sidecar round trip.
pub fn inject_referenced_validation_inputs(
    view: &mut std::borrow::Cow<'_, Snapshot>,
    source: &Snapshot,
    validator: &dyn LanguageAdapter,
    ids: &BTreeSet<SymbolId>,
    eligible: impl Fn(&Container) -> bool,
    project: &dyn Fn(&ContainerId) -> Result<ProjectedContainer, String>,
) -> Vec<Diagnostic> {
    let eligible: Vec<(&ContainerId, &str)> = source
        .containers
        .iter()
        .filter(|(_, container)| eligible(container))
        .map(|(id, container)| (id, container.path_meta.as_str()))
        .collect();
    if eligible.is_empty() {
        return Vec::new();
    }
    let referenced: BTreeSet<String> = validator
        .validation_referenced_paths(view, ids)
        .iter()
        .filter_map(|path| normalize_validation_path(path))
        .collect();
    let candidates: Vec<ContainerId> = eligible
        .into_iter()
        .filter(|(_, path)| referenced.contains(*path))
        .map(|(id, _)| id.clone())
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    materialize_validation_inputs(view.to_mut(), source, &candidates, project)
}

/// Language-neutral mock adapter for engine unit tests of the structured capability hooks: its
/// "language" declares `public` visibilities, a `test_marker` prefix that makes a body a test,
/// and a `skip_marker` counted by [`LanguageAdapter::skipped_test_markers`].
#[cfg(test)]
pub(crate) mod test_support {
    use super::{CompatClass, LanguageAdapter, SoundnessMode};
    use sace_model::{
        ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
    };
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Debug, Clone)]
    pub(crate) struct VocabAdapter {
        pub(crate) public: &'static [&'static str],
        pub(crate) test_marker: &'static str,
        pub(crate) skip_marker: &'static str,
    }

    /// A live `toy` symbol with `visibility` and `body`.
    pub(crate) fn symbol(visibility: &str, body: &str) -> SymbolVersion {
        let mut symbol = SymbolVersion {
            symbol_id: "s".into(),
            alive: true,
            language: "toy".into(),
            kind: "function".into(),
            display_name: "s".into(),
            namespace: "value".into(),
            container_id: "c".into(),
            parent_id: None,
            visibility: visibility.into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("toy", ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        symbol.rehash();
        symbol
    }

    impl Default for VocabAdapter {
        fn default() -> Self {
            Self {
                public: &["visible"],
                test_marker: "@@check",
                skip_marker: "@@skip",
            }
        }
    }

    impl LanguageAdapter for VocabAdapter {
        fn language(&self) -> &'static str {
            "toy"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::DynamicPartial
        }
        fn compute_derived_writes(
            &self,
            _: &Snapshot,
            _: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
            CompatClass::Unknown
        }
        fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            _: &Snapshot,
            _: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
        }
        fn project_container(
            &self,
            _: &Snapshot,
            _: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err("toy adapter does not project".into())
        }
        fn is_public(&self, symbol: &SymbolVersion) -> bool {
            super::visibility_is_one_of(&symbol.visibility, self.public)
        }
        fn is_test(&self, symbol: &SymbolVersion) -> bool {
            symbol.body.trim_start().starts_with(self.test_marker)
        }
        fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
            super::count_markers(&symbol.body, &[self.skip_marker])
        }
        fn test_probe_markers(&self) -> Vec<String> {
            vec![self.test_marker.to_string()]
        }
    }

    #[test]
    fn helpers_are_exact_trimmed_and_case_insensitive() {
        assert!(super::visibility_is_one_of(" Visible ", &["visible"]));
        assert!(!super::visibility_is_one_of("visible(crate)", &["visible"]));
        assert!(!super::visibility_is_one_of("", &["visible"]));
        assert!(!super::visibility_is_one_of("visible", &[]));
        assert_eq!(
            super::count_markers("@@skip a @@skip b", &["@@skip", ""]),
            2
        );
        let adapter = VocabAdapter::default();
        let mut symbol = symbol("", "@@skip");
        assert!(adapter.has_skipped_test(&symbol));
        symbol.body = "plain".into();
        assert!(!adapter.has_skipped_test(&symbol));
    }

    struct Rejecting(VocabAdapter);
    crate::delegate_language_adapter! {
        impl LanguageAdapter for Rejecting => |this| this.0;
        fn validate_scoped(
            &self,
            _: &Snapshot,
            _: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Err(vec![Diagnostic {
                symbol_id: "s".into(),
                line: 1,
                message: "rejected".into(),
                suggestion: None,
            }])
        }
    }

    struct View<'a>(&'a dyn LanguageAdapter);
    crate::delegate_language_adapter! {
        impl LanguageAdapter for View<'_> => |this| this.0;
    }

    /// A wrapper built with `delegate_language_adapter!` answers every method, defaulted ones
    /// included, exactly as its inner adapter, except the methods it writes out (#296). A
    /// trait method added later is forwarded too: the forwarders come from the trait's single
    /// method list, so no wrapper can silently fall back to a default body.
    #[test]
    fn delegated_wrapper_forwards_every_method_but_its_overrides() {
        let inner = Rejecting(VocabAdapter::default());
        let view = View(&inner);
        let snapshot = Snapshot::default();
        let check = BTreeSet::from(["s".to_string()]);
        assert!(inner.0.validate_scoped(&snapshot, &check).is_ok());
        assert!(
            inner.validate_scoped(&snapshot, &check).is_err(),
            "override"
        );
        for direct_packages_only in [false, true] {
            let hints = super::ValidationHints {
                direct_packages_only,
                advisory: direct_packages_only,
                ..super::ValidationHints::default()
            };
            // `validate_scoped_with_hints` is forwarded to the VocabAdapter (which admits), not
            // routed through the trait default into the override.
            assert_eq!(
                inner.validate_scoped_with_hints(&snapshot, &check, hints.clone()),
                Ok(())
            );
            assert_eq!(
                view.validate_scoped_with_hints(&snapshot, &check, hints),
                Ok(())
            );
        }
        assert!(
            view.validate_scoped(&snapshot, &check).is_err(),
            "view forwards the override"
        );
        assert_eq!(view.language(), "toy");
        assert_eq!(view.soundness_mode(), SoundnessMode::DynamicPartial);
        assert_eq!(view.test_probe_markers(), vec!["@@check".to_string()]);
        let test = symbol("visible", "@@check @@skip");
        assert!(view.is_public(&test));
        assert!(view.is_test(&test));
        assert!(view.has_skipped_test(&test));
        assert_eq!(view.skipped_test_markers(&test), 1);
        assert!(view.project_container(&snapshot, &"c".to_string()).is_err());
    }

    /// The defaults encode no language: nothing is public, a test, or skipped, and nothing
    /// parses in memory.
    #[test]
    fn defaults_recognize_nothing_and_require_disk() {
        struct Bare;
        impl LanguageAdapter for Bare {
            fn language(&self) -> &'static str {
                "bare"
            }
            fn soundness_mode(&self) -> SoundnessMode {
                SoundnessMode::DynamicPartial
            }
            fn compute_derived_writes(
                &self,
                _: &Snapshot,
                _: &BTreeMap<SymbolId, SymbolVersion>,
            ) -> BTreeMap<SymbolId, SymbolVersion> {
                BTreeMap::new()
            }
            fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
                CompatClass::Unknown
            }
            fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
                BTreeSet::new()
            }
            fn validate_scoped(
                &self,
                _: &Snapshot,
                _: &BTreeSet<SymbolId>,
            ) -> Result<(), Vec<Diagnostic>> {
                Ok(())
            }
            fn project_container(
                &self,
                _: &Snapshot,
                _: &ContainerId,
            ) -> Result<ProjectedContainer, String> {
                Err(String::new())
            }
        }
        let symbol = symbol("pub", "#[test]\n#[ignore]\nfn t() {}");
        assert!(!Bare.is_public(&symbol));
        assert!(!Bare.is_test(&symbol));
        assert_eq!(Bare.skipped_test_markers(&symbol), 0);
        assert!(Bare.test_probe_markers().is_empty());
        assert_eq!(
            Bare.parse_in_memory("a.rs", "fn a() {}"),
            Err(super::InMemoryParseError::RequiresDisk)
        );
    }
}
