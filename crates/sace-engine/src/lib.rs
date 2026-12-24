//! # `sace-engine` — pure deterministic SACE state machine
//!
//! Deterministic-by-construction engine matching the formally verified SACE v3 specification
//! (`docs/SACE-v2-spec.md`), Quint models (`models/`) and Lean 4 proofs (`proofs/`).
//!
//! Invariants (see `docs/CRATE_ARCHITECTURE.md`):
//! - zero storage-backend or language assumptions: storage plugs in via [`ObjectStore`], every
//!   language via [`LanguageAdapter`]. Enforced by the crate DAG (this crate cannot name
//!   `sace-store-sqlite`, `sace-adapter-stdio` or `sace-git`) and `deny.toml`.
//! - zero wall-clock access: time flows only through the injected [`Clock`]. Enforced by
//!   `clippy.toml` (`SystemTime::now` / `Instant::now` are disallowed methods).
//! - deterministic collections only (`BTreeMap`/`BTreeSet`). Enforced by `clippy.toml`.
//! - zero OS I/O, ambient process state and thread spawning. Enforced by this crate's own
//!   `clippy.toml` (root rules + bans on `std::fs`, `std::process`, `std::env`, `std::net`,
//!   `std::thread::spawn`).

pub use adapter::{
    Clock, CompatClass, ContainerMoveRequest, ContainerRename, DynamicStringWarning,
    ExternalFileEdit, FileRewrite, InMemoryParseError, IncrementalSemanticsPublication,
    IndexedImport, IndexedImportBaseline, IndexedImportResult, IndexedImportSemantics,
    LanguageAdapter, LocalAnalysis, MovePlan, ParsedSymbol, PinnedSourceLookup,
    RuntimePersistenceWarning, SimClock, SoundnessMode, SplicePolicy, SymbolAnalysis,
    SymbolRewrite, SyntaxError, ValidationHints, count_markers, plan_verbatim_moves,
    reverse_dependents, visibility_is_one_of,
};
pub use bloat_guard::{
    BloatCounts, BloatPolicyOptions, BloatReport, BloatSeverity, BloatSignal, BloatSignalKind,
};
pub use commit::DeferredStageGuard;
pub use commit::PREEXISTING_BASE_DIAGNOSTIC_CODE;
pub use commit::{
    CheckedDeltaTx, DeltaCheckSlice, Phase2DeltaOutcome, check_projected_files,
    load_check_slice_delta, load_reanalysis_slice_delta, phase1_check_delta,
    phase1_check_delta_on_slice, phase2_cas_delta,
};
pub use commit::{
    CheckedTx, CommitEngine, CommitError, CommitMeta, ContainerOps, DeferredStage, PROTECTED_REF,
    RebaseReport, StageMode, TxHandle, TxId, apply_overlay, apply_overlay_full, merge_imports,
    reconcile_members, same_container_meta, validate_container_path,
};
pub use commit::{commit_policy_violations, phase2_cas_delta_with_policy, reanalyze_tx_delta};
pub use cross_lang::{
    CanonicalField, CanonicalSchema, CanonicalType, ContractBinding, ContractRole,
};
pub use dag::{CommitGraph, check_commit_seq};
pub use graph_audit::{
    Completeness, ContainerTally, GraphHealth, UnresolvedCategory, UnresolvedEdge,
    UnresolvedRatchet,
};
pub use impact::{ImpactTestPlan, ImpactedTest, find_impacted_tests, find_impacted_tests_in_tx};
pub use merge::{
    FastForward, MergeConflict, MergeEngine, MergeOutcome, MergeResolution, classify_fast_forward,
};
pub use policy::PolicyContext;
pub use rename::rename_identifier_in_code;
pub use review_packet::{
    ReviewPacketInput, canonical_resolution_digest, check_branch_protection,
    compute_merge_proposal, compute_review_packet, diff_changed_symbols,
    matching_branch_protections, ref_pattern_matches, verify_bound_approval,
};
pub use router::{PathFilter, RouterAdapter, scope_snapshot};
pub use search::{ScoredSymbol, SearchFilter};
pub use slice::{MemberIndex, PrSlice, SliceError, SlicePlan};
pub use split_suggest::{SplitBoundarySymbol, SplitCluster, SplitSuggestion, suggest_split};
pub use store::{
    CachedTestResult, CommitPins, DEFAULT_TEST_CACHE_MAX_BYTES, DEFAULT_TEST_CACHE_TTL_MS,
    DeltaCommit, EPOCH_MS_THRESHOLD, ExportProvenance, GitSyncLanding, MAX_AUTO_TEST_CACHE_BYTES,
    MAX_TEST_CACHE_ENTRIES, MIN_AUTO_TEST_CACHE_BYTES, MemoryStore, ObjectStore, Scratch,
    ScratchStore, StoreError, TEST_CACHE_ROW_OVERHEAD_BYTES, TEST_CACHE_TOUCH_DEBOUNCE_MS,
    TestCacheConfig, TestCacheExportEntry, TestCachePruneOptions, TestCachePruneReport,
    TestCacheStats, TestCacheStore, cached_test_raw_bytes, check_cacheable_test_result,
    is_cache_entry_expired, normalized_git_sha, parse_byte_size, parse_duration_ms,
};
pub use warnings::{StaleItem, WarningCursor, WarningDelivery};

pub mod adapter;
pub mod bloat_guard;
pub mod bridges;
pub mod cleanup;
pub mod commit;
pub mod cross_lang;
pub mod dag;
pub mod graph_audit;
pub mod impact;
pub mod merge;
pub mod merge3;
pub mod overlay;
pub mod policy;
pub mod rename;
pub mod review_packet;
pub mod router;
pub mod search;
pub mod slice;
pub mod split_suggest;
pub mod store;
pub mod warnings;
