//! Core language-agnostic data model (SACE v3 §2).
//!
//! Zero OS I/O: this crate's own `clippy.toml` bans `std::fs`, `std::process`, `std::env`,
//! `std::net` and thread spawning on top of the workspace rules.
//!
//! Uses `BTreeMap` / `BTreeSet` everywhere (never `HashMap` / `HashSet`) so iteration order
//! and content hashing are 100% deterministic across runs, machines, and DST replays.

pub use policy::{
    AllowOnlyRule, BranchAuditRecord, BranchPolicy, BranchReason, CallerPolicyScope, CleanupGate,
    CleanupItemReport, CleanupReport, CleanupViolation, ForbidImportRule, ForbidPatternRule,
    ForbidTermRule, PolicyEnforcement, PolicyViolation, RepoPolicy, SealInboundRule, TermScope,
};
pub use review_packet::{
    BranchAction, BranchProtection, CanonicalEncoder, ChangedSymbolEntry, MergeProposal,
    ProposalId, ResolvedConflictEntry, ReviewApprovalError, ReviewDigest, ReviewPacket,
    canonical_protection_bytes, canonical_protection_hash,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub type SymbolId = String;
pub type ContainerId = String;
pub type Namespace = String;
pub type BodyHash = String;
pub type VersionHash = String;
pub type ContractHash = String;
pub type SnapshotId = String;
pub type CommitId = String;
pub type RefName = String;
pub type AgentId = String;

/// Deterministic hex-encoded SHA-256 helper.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_digest(&Sha256::digest(bytes))
}

fn hex_digest(digest: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// SHA-256 over the canonical `serde_json` encoding of `value` (the content-address of every
/// container, snapshot and commit).
///
/// The bytes are EXACTLY `serde_json::to_vec(value)`: changing the encoding would re-address
/// every stored object and break existing databases (see `crates/sace-sim/tests/fixtures`).
///
/// # Panics
///
/// Never in practice. `serde_json` serialization only fails for a `Serialize` impl that returns
/// an error or a map with non-string keys; every caller hashes derive-`Serialize` tuples of
/// `String`, integers, `bool`, `Vec`, and `String`-keyed `BTreeMap`/`BTreeSet`, which cannot
/// fail. Panicking (rather than hashing a fallback) is deliberate: a silent fallback would let
/// two distinct objects share one address.
pub fn content_hash<T: Serialize + ?Sized>(value: &T) -> String {
    #[expect(
        clippy::expect_used,
        reason = "serde_json cannot fail on the String-keyed derive types hashed here (see doc); \
                  this is the single audited infallible-encoding site in the workspace"
    )]
    let bytes =
        serde_json::to_vec(value).expect("canonical JSON encoding of a hashable SACE object");
    sha256_hex(&bytes)
}

/// Hash ordered snapshot roots using the same canonical JSON as [`Snapshot::compute_id`].
/// The input is sorted by object ID and already reflects overrides and container deletions.
/// At most one encoded root pair is buffered.
pub fn snapshot_id_from_roots<E>(
    symbols: impl Iterator<Item = Result<(String, String), E>>,
    containers: impl Iterator<Item = Result<(String, String), E>>,
    json_error: impl Fn(serde_json::Error) -> E,
) -> Result<SnapshotId, E> {
    let mut hash = Sha256::new();
    let mut encoded_pair = Vec::new();
    hash.update(b"[");
    hash_root_list(&mut hash, &mut encoded_pair, symbols, &json_error)?;
    hash.update(b",");
    hash_root_list(&mut hash, &mut encoded_pair, containers, &json_error)?;
    hash.update(b"]");
    Ok(hex_digest(&hash.finalize()))
}

fn hash_root_list<E>(
    hash: &mut Sha256,
    encoded_pair: &mut Vec<u8>,
    roots: impl Iterator<Item = Result<(String, String), E>>,
    json_error: &impl Fn(serde_json::Error) -> E,
) -> Result<(), E> {
    hash.update(b"[");
    for (index, root) in roots.enumerate() {
        if index != 0 {
            hash.update(b",");
        }
        encoded_pair.clear();
        serde_json::to_writer(&mut *encoded_pair, &root?).map_err(json_error)?;
        hash.update(&*encoded_pair);
    }
    hash.update(b"]");
    Ok(())
}

/// Typed dependency edge between symbols or cross-language contract nodes (§2.3).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EdgeKind {
    Calls,
    References,
    TypeRef,
    Instantiates,
    ChildOf,
    Implements,
    Extends,
    TraitImpl,
    DerivesContract,
    CrossLangContract,
    Unresolved,
    /// A syntactic member call (`<unknown>.method(...)`) whose receiver type could not be
    /// resolved statically. Target `to` encodes `"<method>/<arity>"` (see
    /// [`DependencyEdge::unresolved_member_call`]). Never treated as a resolved edge, but
    /// retained for package-scoped candidate caller discovery, orphan suppression, and
    /// on-demand LSP resolution.
    UnresolvedMemberCall,
    /// A documentation or prose reference (for example, a Markdown link or heading anchor).
    /// Rewritten by document moves, but never traversed by executable code impact selection
    /// or test closure caching.
    DocLink,
    /// A call observed while executing code (`run_tests(record_runtime_edges: true)`). Never
    /// stored in `SymbolVersion::refs`: runtime edges live beside the static graph
    /// ([`RuntimeEdge`]) and are only reported by read tools (`callers`, `find_impacted_tests`).
    ObservedRuntime,
}

impl EdgeKind {
    /// Whether this edge points to a resolved symbol rather than an unresolved target string.
    #[must_use]
    pub const fn is_resolved(&self) -> bool {
        !matches!(self, Self::Unresolved | Self::UnresolvedMemberCall)
    }

    /// Whether this edge represents an executable code relationship (as opposed to a
    /// documentation-only link).
    #[must_use]
    pub const fn is_code_edge(&self) -> bool {
        !matches!(self, Self::DocLink)
    }

    /// Whether this edge records an unresolved member call (`<unknown>.method(...)`).
    #[must_use]
    pub const fn is_unresolved_member_call(&self) -> bool {
        matches!(self, Self::UnresolvedMemberCall)
    }
}

/// One caller -> callee transition recorded while running tests, with its provenance.
/// Persisted beside (never inside) the static symbol graph, so symbol hashes never change.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RuntimeEdge {
    pub from: SymbolId,
    pub to: SymbolId,
    /// What observed it (e.g. the `run_tests` command line).
    pub observed_by: String,
    /// The commit whose code was executed.
    pub commit_id: CommitId,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DependencyEdge {
    pub to: SymbolId,
    pub kind: EdgeKind,
}

impl DependencyEdge {
    /// Construct an [`EdgeKind::UnresolvedMemberCall`] edge encoding `"<method>/<arity>"`.
    #[must_use]
    pub fn unresolved_member_call(method: &str, arity: usize) -> Self {
        Self {
            to: format!("{method}/{arity}"),
            kind: EdgeKind::UnresolvedMemberCall,
        }
    }

    /// Decode an [`EdgeKind::UnresolvedMemberCall`] edge into `(method_name, Option<arity>)`.
    #[must_use]
    pub fn decode_unresolved_member_call(&self) -> Option<(&str, Option<usize>)> {
        if !self.kind.is_unresolved_member_call() {
            return None;
        }
        match self.to.rsplit_once('/') {
            Some((method, arity_str)) if !method.is_empty() => {
                if let Ok(arity) = arity_str.parse::<usize>() {
                    Some((method, Some(arity)))
                } else {
                    Some((self.to.as_str(), None))
                }
            }
            _ if !self.to.is_empty() => Some((self.to.as_str(), None)),
            _ => None,
        }
    }
}

/// Namespace- and parent-aware scope uniqueness key (§3.3, §7).
///
/// Two live symbols collide only when they share the container, the structural parent, the
/// adapter-defined namespace and the display name. `parent_id` keeps same-named members of
/// distinct parents apart (e.g. `new` in two `impl` blocks of one file, issue #278) while two
/// same-named members of ONE parent (or two top-level symbols, `parent_id: None`) still collide.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ScopeKey {
    pub container_id: ContainerId,
    pub parent_id: Option<SymbolId>,
    pub namespace: Namespace,
    pub display_name: String,
}

/// `(container, namespace, name)`, followed by `under parent <id>` for a structural member.
impl std::fmt::Display for ScopeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "({}, {}, {})",
            self.container_id, self.namespace, self.display_name
        )?;
        if let Some(parent) = &self.parent_id {
            write!(f, " under parent `{parent}`")?;
        }
        Ok(())
    }
}

/// Public face of a symbol that callers & structural dependents may rely on (§5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Face {
    pub alive: bool,
    pub display_name: String,
    pub namespace: Namespace,
    pub container_id: ContainerId,
    pub parent_id: Option<SymbolId>,
    pub visibility: String,
    pub contract_hash: ContractHash,
}

/// Opaque contract object interpreted by the owning `LanguageAdapter` (§2.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contract {
    pub contract_hash: ContractHash,
    pub language: String,
    pub surface: String,
}

impl Contract {
    pub fn new(language: impl Into<String>, surface: impl Into<String>) -> Self {
        let language = language.into();
        let surface = surface.into();
        let hash = sha256_hex(format!("{language}\0{surface}").as_bytes());
        Self {
            contract_hash: hash,
            language,
            surface,
        }
    }
}

/// Immutable versioned symbol record (§2.1).
///
/// Strictly separates `body_hash` (canonical body only — invariant across renames/moves)
/// from `version_hash` (full record including metadata — visible in snapshot history).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolVersion {
    pub symbol_id: SymbolId,
    pub alive: bool,
    pub language: String,
    pub kind: String,
    pub display_name: String,
    pub namespace: Namespace,
    pub container_id: ContainerId,
    pub parent_id: Option<SymbolId>,
    pub visibility: String,
    pub body: String,
    pub doc: String,
    pub contract: Contract,
    pub refs: BTreeSet<DependencyEdge>,
    pub order_rank: u64,
    pub body_hash: BodyHash,
    pub version_hash: VersionHash,
    /// Commit provenance for causal N-way merge (spec §5.4, `proofs/SACE/Merge.lean`).
    pub body_commit: CommitId,
    pub meta_commit: CommitId,
    pub last_commit: CommitId,
    /// Monotonic revision counter on a linear ref for fast Phase 2 version checks.
    pub sym_ver: u64,
    /// Exact 1-based declaration line in the imported Git file, when the adapter reports one
    /// (e.g. the TypeScript adapter). Display/location metadata only: deliberately excluded from
    /// `body_hash`, `version_hash` and the snapshot id, and absent from legacy stored records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
}

impl SymbolVersion {
    /// Compute canonical `body_hash` solely from the normalized body & language.
    pub fn compute_body_hash(language: &str, body: &str) -> BodyHash {
        sha256_hex(format!("body:{language}\0{body}").as_bytes())
    }

    /// Compute `version_hash` over `body_hash` plus all metadata.
    #[expect(
        clippy::too_many_arguments,
        reason = "one positional argument per hashed field, in hash order; a struct would hide that order"
    )]
    pub fn compute_version_hash(
        symbol_id: &str,
        alive: bool,
        body_hash: &str,
        kind: &str,
        display_name: &str,
        namespace: &str,
        container_id: &str,
        parent_id: Option<&str>,
        visibility: &str,
        doc: &str,
        contract_hash: &str,
        order_rank: u64,
    ) -> VersionHash {
        let payload = format!(
            "ver:{symbol_id}\0{alive}\0{body_hash}\0{kind}\0{display_name}\0{namespace}\0{container_id}\0{}\0{visibility}\0{doc}\0{contract_hash}\0{order_rank}",
            parent_id.unwrap_or("")
        );
        sha256_hex(payload.as_bytes())
    }

    /// Recompute `body_hash` and `version_hash` deterministically.
    pub fn rehash(&mut self) {
        self.body_hash = Self::compute_body_hash(&self.language, &self.body);
        self.version_hash = Self::compute_version_hash(
            &self.symbol_id,
            self.alive,
            &self.body_hash,
            &self.kind,
            &self.display_name,
            &self.namespace,
            &self.container_id,
            self.parent_id.as_deref(),
            &self.visibility,
            &self.doc,
            &self.contract.contract_hash,
            self.order_rank,
        );
    }

    /// Rename a symbol without modifying its body (`body_hash` stays identical; `version_hash` changes).
    pub fn renamed(&self, new_name: impl Into<String>) -> Self {
        let mut next = self.clone();
        next.display_name = new_name.into();
        next.rehash();
        next
    }

    /// Move a symbol to another container without modifying its body (`body_hash` stays identical).
    pub fn moved(&self, new_container: impl Into<ContainerId>) -> Self {
        let mut next = self.clone();
        next.container_id = new_container.into();
        next.rehash();
        next
    }

    /// Create a tombstone record for a deleted symbol (permanent `symbol_id` is never reused).
    pub fn deleted(&self) -> Self {
        let mut next = self.clone();
        next.alive = false;
        next.body.clear();
        next.refs.clear();
        next.parent_id = None;
        next.rehash();
        next
    }

    pub fn face(&self) -> Face {
        Face {
            alive: self.alive,
            display_name: self.display_name.clone(),
            namespace: self.namespace.clone(),
            container_id: self.container_id.clone(),
            parent_id: self.parent_id.clone(),
            visibility: self.visibility.clone(),
            contract_hash: self.contract.contract_hash.clone(),
        }
    }

    pub fn scope_key(&self) -> ScopeKey {
        ScopeKey {
            container_id: self.container_id.clone(),
            parent_id: self.parent_id.clone(),
            namespace: self.namespace.clone(),
            display_name: self.display_name.clone(),
        }
    }

    /// Resolved outgoing dependencies (excludes `EdgeKind::Unresolved` and `EdgeKind::UnresolvedMemberCall`).
    pub fn resolved_deps(&self) -> BTreeSet<SymbolId> {
        self.refs
            .iter()
            .filter(|e| e.kind.is_resolved())
            .map(|e| e.to.clone())
            .collect()
    }
}

/// Ordered runtime dependency entry on a container (§2.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepOrderEntry {
    pub container_id: ContainerId,
    pub side_effect_only: bool,
}

/// Generic language-agnostic scope/container object (§2.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
    pub container_id: ContainerId,
    pub language: String,
    pub kind: String,
    pub path_meta: String,
    pub members: Vec<SymbolId>,
    pub dep_order: Vec<DepOrderEntry>,
    /// External/stdlib/package imports & header directives preserved verbatim by the owning
    /// `LanguageAdapter` (e.g., TS `import ... from "node:fs"`, Go `import "fmt"`, Python `import os`).
    #[serde(default)]
    pub external_imports: Vec<String>,
    pub ordering_sensitive: bool,
    pub order_ver: u64,
    pub container_hash: String,
}

impl Container {
    pub fn new(
        container_id: impl Into<ContainerId>,
        language: impl Into<String>,
        kind: impl Into<String>,
        path_meta: impl Into<String>,
        ordering_sensitive: bool,
    ) -> Self {
        let mut c = Self {
            container_id: container_id.into(),
            language: language.into(),
            kind: kind.into(),
            path_meta: path_meta.into(),
            members: Vec::new(),
            dep_order: Vec::new(),
            external_imports: Vec::new(),
            ordering_sensitive,
            order_ver: 0,
            container_hash: String::new(),
        };
        c.rehash();
        c
    }

    pub fn rehash(&mut self) {
        self.container_hash = content_hash(&(
            &self.container_id,
            &self.language,
            &self.kind,
            &self.path_meta,
            &self.members,
            &self.dep_order,
            &self.external_imports,
            self.ordering_sensitive,
            self.order_ver,
        ));
    }
}

/// Immutable point-in-time snapshot of the entire symbol DAG (§2.6).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub snapshot_id: SnapshotId,
    pub symbols: BTreeMap<SymbolId, SymbolVersion>,
    pub containers: BTreeMap<ContainerId, Container>,
}

impl Snapshot {
    pub fn compute_id(&mut self) {
        let sym_roots: Vec<(&String, &String)> = self
            .symbols
            .iter()
            .map(|(id, sv)| (id, &sv.version_hash))
            .collect();
        let ctr_roots: Vec<(&String, &String)> = self
            .containers
            .iter()
            .map(|(id, c)| (id, &c.container_hash))
            .collect();
        self.snapshot_id = content_hash(&(sym_roots, ctr_roots));
    }

    pub fn from_maps(
        symbols: BTreeMap<SymbolId, SymbolVersion>,
        containers: BTreeMap<ContainerId, Container>,
    ) -> Self {
        let mut s = Self {
            snapshot_id: String::new(),
            symbols,
            containers,
        };
        s.compute_id();
        s
    }

    pub fn live_symbols(&self) -> impl Iterator<Item = (&SymbolId, &SymbolVersion)> {
        self.symbols.iter().filter(|(_, sv)| sv.alive)
    }

    /// Group live symbols by container in one pass over the snapshot.
    /// Containers and their symbols are ordered by ID.
    #[must_use]
    pub fn live_symbols_by_container(&self) -> BTreeMap<&str, Vec<&SymbolVersion>> {
        let mut grouped: BTreeMap<&str, Vec<&SymbolVersion>> = BTreeMap::new();
        for (_, symbol) in self.live_symbols() {
            grouped
                .entry(symbol.container_id.as_str())
                .or_default()
                .push(symbol);
        }
        grouped
    }

    /// Look up a container's live members in the container's stored order.
    #[must_use]
    pub fn live_symbols_in_container<'a>(&'a self, container_id: &str) -> Vec<&'a SymbolVersion> {
        self.containers
            .get(container_id)
            .into_iter()
            .flat_map(|container| &container.members)
            .filter_map(|id| self.symbols.get(id))
            .filter(|symbol| symbol.alive && symbol.container_id == container_id)
            .collect()
    }
}

/// Immutable DAG commit supporting both 1-parent normal commits and N-parent N-way merges (§2.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub commit_id: CommitId,
    pub parents: Vec<CommitId>,
    pub snapshot_id: SnapshotId,
    pub agent_id: AgentId,
    pub seq: u64,
    pub written_symbols: BTreeSet<SymbolId>,
    /// Optional human/agent commit message (`commit` tool `message`). Absent on legacy commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Commit wall time in ms since the Unix epoch, read from the injected `Clock` by the
    /// caller (never inside the pure engine). Absent on legacy commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<u64>,
}

impl Commit {
    pub fn new(
        parents: Vec<CommitId>,
        snapshot_id: SnapshotId,
        agent_id: impl Into<AgentId>,
        seq: u64,
        written_symbols: BTreeSet<SymbolId>,
    ) -> Self {
        let agent_id = agent_id.into();
        Self {
            commit_id: content_hash(&(&parents, &snapshot_id, &agent_id, seq, &written_symbols)),
            parents,
            snapshot_id,
            agent_id,
            seq,
            written_symbols,
            message: None,
            timestamp_ms: None,
        }
    }

    /// Attach an optional `message` and `timestamp_ms` and re-derive `commit_id`.
    ///
    /// With both `None` the commit (and its id) is byte-identical to [`Commit::new`], so every
    /// pre-existing commit id stays valid; otherwise both fields are part of the content hash.
    #[must_use]
    pub fn with_meta(mut self, message: Option<String>, timestamp_ms: Option<u64>) -> Self {
        self.message = message.filter(|m| !m.trim().is_empty());
        self.timestamp_ms = timestamp_ms;
        self.commit_id = if self.message.is_none() && self.timestamp_ms.is_none() {
            content_hash(&(
                &self.parents,
                &self.snapshot_id,
                &self.agent_id,
                self.seq,
                &self.written_symbols,
            ))
        } else {
            content_hash(&(
                &self.parents,
                &self.snapshot_id,
                &self.agent_id,
                self.seq,
                &self.written_symbols,
                &self.message,
                self.timestamp_ms,
            ))
        };
        self
    }
}

/// Structured diagnostic anchored to a `symbol_id` and line-within-symbol (§4, §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub symbol_id: SymbolId,
    pub line: u32,
    pub message: String,
    pub suggestion: Option<String>,
}

/// `suggestion` prefix of a [`Diagnostic`] reporting that the check itself did not run
/// (admission refused, tool missing, crashed or timed out). It says nothing about the code,
/// so it is never excused as inherited and never serves as the baseline that excuses others.
pub const CHECK_NOT_RUN: &str = "check did not run";

/// `suggestion` prefix of a [`Diagnostic`] from a check that stopped before covering its whole
/// set (a parse, load or configuration error). The finding is real, but code the checker never
/// reached may hold others, so it counts as [`CHECK_NOT_RUN`] does.
pub const CHECK_INCOMPLETE: &str = "check did not finish";

impl Diagnostic {
    /// A [`CHECK_NOT_RUN`] diagnostic, with optional `advice` for retrying.
    #[must_use]
    pub fn not_run(symbol_id: SymbolId, line: u32, message: String, advice: Option<&str>) -> Self {
        let suggestion = advice.map_or_else(
            || CHECK_NOT_RUN.to_owned(),
            |advice| format!("{CHECK_NOT_RUN}; {advice}"),
        );
        Self {
            symbol_id,
            line,
            message,
            suggestion: Some(suggestion),
        }
    }

    /// This finding, marked as coming from a check that did not cover its whole set
    /// ([`CHECK_INCOMPLETE`]). Keeps the existing suggestion as advice.
    #[must_use]
    pub fn incomplete(mut self) -> Self {
        if !self.is_not_run() {
            self.suggestion = Some(self.suggestion.map_or_else(
                || CHECK_INCOMPLETE.to_owned(),
                |advice| format!("{CHECK_INCOMPLETE}; {advice}"),
            ));
        }
        self
    }

    /// Whether the check that reported this left code unchecked: it did not run
    /// ([`CHECK_NOT_RUN`]) or did not finish ([`CHECK_INCOMPLETE`]).
    #[must_use]
    pub fn is_not_run(&self) -> bool {
        self.suggestion
            .as_deref()
            .is_some_and(|s| s.starts_with(CHECK_NOT_RUN) || s.starts_with(CHECK_INCOMPLETE))
    }
}

/// Non-fatal spec/lint advisory emitted by a language adapter and governed by
/// `[[policy.adapter_rule]]` (#337). Hard syntax, type, and structural errors stay in
/// `LanguageAdapter::validate_scoped` (`Result<(), Vec<Diagnostic>>`) so `enforcement = "off"`
/// can never silence a hard error by construction (`proofs/SACE/PolicyGate.lean`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AdapterAdvisory {
    /// Stable rule identifier (e.g. `"css/unknown-property"`, `"html/dangling-id-ref"`).
    pub code: String,
    pub symbol_id: SymbolId,
    /// Repo-relative container path used for `[[policy.adapter_rule]]` glob matching.
    pub container_path: String,
    /// 1-based line number within the symbol body.
    pub line: u32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// One-way projected file + symbol source map (§6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolMapEntry {
    pub start_byte: usize,
    pub end_byte: usize,
    pub symbol_id: Option<SymbolId>,
    pub line_offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectedContainer {
    pub files: BTreeMap<String, String>,
    pub maps: BTreeMap<String, Vec<SymbolMapEntry>>,
}

pub mod policy;
pub mod review_packet;
