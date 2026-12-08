// Package protocol is the wire contract between the SACE core and the Go language adapter
// sidecar (`sace-adapter-go`).
//
// Every struct here mirrors, field for field, the serde encoding of the Rust types the stdio
// client in `crates/sace-adapter-stdio/src/lib.rs` sends and decodes (`sace-model` and
// `sace-engine::adapter`). The wire is one JSON object per line over stdin/stdout:
//
//	request:  {"id": u64, "method": "<name>", "params": {...}}
//	response: {"id": u64, "ok": true,  "result": <value>}
//	          {"id": u64, "ok": false, "error": "<message>"}
//
// This is SACE's JSON-RPC dialect (`ok`/`error` string, not JSON-RPC 2.0 `error` objects); the
// optional `"jsonrpc": "2.0"` member is accepted on requests and ignored.
//
// Two Go-vs-serde pitfalls are handled here so backend packages never have to think about them:
//
//   - A nil Go slice or map encodes as `null`, which serde rejects for a non-`Option`
//     `Vec`/`BTreeSet`/`BTreeMap`. The MarshalJSON methods below emit `[]` / `{}` instead.
//   - Content hashes must be byte-identical to `serde_json::to_vec`; see hash.go.
//
// The backend interfaces at the bottom of this file are implemented by the sibling packages
// `internal/extract`, `internal/contract`, `internal/refs`, `internal/check`,
// `internal/project` and `internal/rename`, which register themselves from an `init` function
// (see registry.go). `internal/server` dispatches RPCs to whatever is registered.
package protocol

import "encoding/json"

// Language is the `language` tag of every Go symbol, container and contract.
const Language = "go"

// AdapterName and AdapterVersion are reported by `initialize`.
const (
	AdapterName    = "sace-adapter-go"
	AdapterVersion = "0.1.0"
)

// ProtocolVersion identifies the wire dialect described in the package doc.
const ProtocolVersion = "sace-stdio/1"

// Identifier aliases mirroring `sace_model` (all plain strings on the wire).
type (
	SymbolID    = string
	ContainerID = string
	Namespace   = string
)

// ---------------------------------------------------------------------------------------------
// sace-model types
// ---------------------------------------------------------------------------------------------

// EdgeKind mirrors `sace_model::EdgeKind` (serialized as the bare variant name).
type EdgeKind string

// EdgeKind variants, in Rust declaration order (which is also their `Ord` order).
const (
	EdgeCalls             EdgeKind = "Calls"
	EdgeReferences        EdgeKind = "References"
	EdgeTypeRef           EdgeKind = "TypeRef"
	EdgeInstantiates      EdgeKind = "Instantiates"
	EdgeChildOf           EdgeKind = "ChildOf"
	EdgeImplements        EdgeKind = "Implements"
	EdgeExtends           EdgeKind = "Extends"
	EdgeTraitImpl         EdgeKind = "TraitImpl"
	EdgeDerivesContract   EdgeKind = "DerivesContract"
	EdgeCrossLangContract EdgeKind = "CrossLangContract"
	EdgeUnresolved        EdgeKind = "Unresolved"
	// EdgeObservedRuntime is never stored in `SymbolVersion.Refs`; listed for completeness.
	EdgeObservedRuntime EdgeKind = "ObservedRuntime"
)

// DependencyEdge mirrors `sace_model::DependencyEdge`.
type DependencyEdge struct {
	To   SymbolID `json:"to"`
	Kind EdgeKind `json:"kind"`
}

// Contract mirrors `sace_model::Contract`. Build one with NewContract so the hash matches
// `Contract::new` (the core re-hashes anyway, but snapshots should be self-consistent).
type Contract struct {
	ContractHash string `json:"contract_hash"`
	Language     string `json:"language"`
	Surface      string `json:"surface"`
}

// SymbolVersion mirrors `sace_model::SymbolVersion`.
type SymbolVersion struct {
	SymbolID    SymbolID         `json:"symbol_id"`
	Alive       bool             `json:"alive"`
	Language    string           `json:"language"`
	Kind        string           `json:"kind"`
	DisplayName string           `json:"display_name"`
	Namespace   Namespace        `json:"namespace"`
	ContainerID ContainerID      `json:"container_id"`
	ParentID    *SymbolID        `json:"parent_id"` // `Option<SymbolId>`: nil encodes as null.
	Visibility  string           `json:"visibility"`
	Body        string           `json:"body"`
	Doc         string           `json:"doc"`
	Contract    Contract         `json:"contract"`
	Refs        []DependencyEdge `json:"refs"` // `BTreeSet`: never null on the wire.
	OrderRank   uint64           `json:"order_rank"`
	BodyHash    string           `json:"body_hash"`
	VersionHash string           `json:"version_hash"`
	BodyCommit  string           `json:"body_commit"`
	MetaCommit  string           `json:"meta_commit"`
	LastCommit  string           `json:"last_commit"`
	SymVer      uint64           `json:"sym_ver"`
	// SourceLine is the 1-based declaration line in the imported file (display metadata only,
	// excluded from every hash).
	SourceLine *uint32 `json:"source_line,omitempty"`
}

// DepOrderEntry mirrors `sace_model::DepOrderEntry`.
type DepOrderEntry struct {
	ContainerID    ContainerID `json:"container_id"`
	SideEffectOnly bool        `json:"side_effect_only"`
}

// Container mirrors `sace_model::Container` (one Go source file).
type Container struct {
	ContainerID ContainerID     `json:"container_id"`
	Language    string          `json:"language"`
	Kind        string          `json:"kind"`
	PathMeta    string          `json:"path_meta"`
	Members     []SymbolID      `json:"members"`
	DepOrder    []DepOrderEntry `json:"dep_order"`
	// ExternalImports holds header lines preserved verbatim (package clause, `import` specs of
	// stdlib / third-party packages, build constraints).
	ExternalImports   []string `json:"external_imports"`
	OrderingSensitive bool     `json:"ordering_sensitive"`
	OrderVer          uint64   `json:"order_ver"`
	ContainerHash     string   `json:"container_hash"`
}

// Snapshot mirrors `sace_model::Snapshot`.
type Snapshot struct {
	SnapshotID string                     `json:"snapshot_id"`
	Symbols    map[SymbolID]SymbolVersion `json:"symbols"`
	Containers map[ContainerID]Container  `json:"containers"`
}

// Diagnostic mirrors `sace_model::Diagnostic`: `Line` is 1-based relative to the symbol body.
type Diagnostic struct {
	SymbolID   SymbolID `json:"symbol_id"`
	Line       uint32   `json:"line"`
	Message    string   `json:"message"`
	Suggestion *string  `json:"suggestion"`
}

// SymbolMapEntry mirrors `sace_model::SymbolMapEntry`.
type SymbolMapEntry struct {
	StartByte  uint64    `json:"start_byte"`
	EndByte    uint64    `json:"end_byte"`
	SymbolID   *SymbolID `json:"symbol_id"`
	LineOffset uint32    `json:"line_offset"`
}

// ProjectedContainer mirrors `sace_model::ProjectedContainer`.
type ProjectedContainer struct {
	Files map[string]string           `json:"files"`
	Maps  map[string][]SymbolMapEntry `json:"maps"`
}

// ---------------------------------------------------------------------------------------------
// sace-engine adapter types
// ---------------------------------------------------------------------------------------------

// SoundnessMode mirrors `sace_engine::SoundnessMode`.
type SoundnessMode string

// SoundnessMode variants.
const (
	StaticSound    SoundnessMode = "StaticSound"
	DynamicPartial SoundnessMode = "DynamicPartial"
)

// CompatClass mirrors `sace_engine::CompatClass`.
type CompatClass string

// CompatClass variants.
const (
	CompatIdentical  CompatClass = "Identical"
	CompatCompatible CompatClass = "Compatible"
	CompatBreaking   CompatClass = "Breaking"
	CompatUnknown    CompatClass = "Unknown"
)

// SyntaxError mirrors `sace_engine::SyntaxError` (1-based line within the parsed body).
type SyntaxError struct {
	Line    uint32 `json:"line"`
	Message string `json:"message"`
}

// ParsedSymbol mirrors `sace_engine::ParsedSymbol`: the result of `parse_symbol`. `Ok` is false
// when the body is not exactly one parseable declaration (fill SyntaxError then).
type ParsedSymbol struct {
	Ok          bool         `json:"ok"`
	Kind        *string      `json:"kind,omitempty"`
	Namespace   *string      `json:"namespace,omitempty"`
	DisplayName *string      `json:"display_name,omitempty"`
	Visibility  *string      `json:"visibility,omitempty"`
	Contract    *Contract    `json:"contract,omitempty"`
	Doc         *string      `json:"doc,omitempty"`
	SyntaxError *SyntaxError `json:"syntax_error,omitempty"`
}

// SymbolAnalysis is the `analyze_symbol` reply: re-extracted refs, contract and doc of one
// (possibly edited) symbol. A nil Doc keeps the stored doc; a pointer to "" clears it.
type SymbolAnalysis struct {
	Refs     []DependencyEdge `json:"refs"`
	Contract Contract         `json:"contract"`
	Doc      *string          `json:"doc,omitempty"`
}

// ContainerMoveRequest mirrors `sace_engine::ContainerMoveRequest`.
type ContainerMoveRequest struct {
	FromPath string `json:"from_path"`
	ToPath   string `json:"to_path"`
}

// SymbolRewrite mirrors `sace_engine::SymbolRewrite`.
type SymbolRewrite struct {
	SymbolID SymbolID `json:"symbol_id"`
	Body     string   `json:"body"`
}

// ContainerRename mirrors `sace_engine::ContainerRename`. ExternalImports is an
// `Option<Vec<String>>`: nil keeps the old header lines, a non-nil (even empty) slice replaces them.
type ContainerRename struct {
	FromPath        string          `json:"from_path"`
	ToPath          string          `json:"to_path"`
	ExternalImports []string        `json:"external_imports"`
	SymbolRewrites  []SymbolRewrite `json:"symbol_rewrites,omitempty"`
}

// FileRewrite mirrors `sace_engine::FileRewrite` (same ExternalImports rule as ContainerRename).
type FileRewrite struct {
	Path            string          `json:"path"`
	ExternalImports []string        `json:"external_imports"`
	SymbolRewrites  []SymbolRewrite `json:"symbol_rewrites,omitempty"`
}

// ExternalFileEdit mirrors `sace_engine::ExternalFileEdit` (advisory, never staged).
type ExternalFileEdit struct {
	Path   string `json:"path"`
	Line   uint32 `json:"line"`
	Before string `json:"before"`
	After  string `json:"after"`
	Reason string `json:"reason"`
}

// DynamicStringWarning mirrors `sace_engine::DynamicStringWarning`.
type DynamicStringWarning struct {
	Path    string `json:"path"`
	Line    uint32 `json:"line"`
	Snippet string `json:"snippet"`
	Reason  string `json:"reason"`
}

// RuntimePersistenceWarning mirrors `sace_engine::RuntimePersistenceWarning`.
type RuntimePersistenceWarning struct {
	Symbol     string `json:"symbol"`
	Kind       string `json:"kind"`
	Reason     string `json:"reason"`
	Suggestion string `json:"suggestion"`
}

// MovePlan mirrors `sace_engine::MovePlan` (every field is `#[serde(default)]`).
type MovePlan struct {
	ContainerRenames           []ContainerRename           `json:"container_renames,omitempty"`
	FileRewrites               []FileRewrite               `json:"file_rewrites,omitempty"`
	ExternalFileEdits          []ExternalFileEdit          `json:"external_file_edits,omitempty"`
	DynamicStringWarnings      []DynamicStringWarning      `json:"dynamic_string_warnings,omitempty"`
	RuntimePersistenceWarnings []RuntimePersistenceWarning `json:"runtime_persistence_warnings,omitempty"`
}

// ---------------------------------------------------------------------------------------------
// RPC envelope, per-method params and results
// ---------------------------------------------------------------------------------------------

// RPC method names. Everything the Rust `StdioAdapter` calls, plus the parity aliases the TS and
// Python sidecars accept, plus `initialize` / `shutdown` for direct clients and tests.
const (
	MethodInitialize           = "initialize"
	MethodShutdown             = "shutdown"
	MethodImportRepo           = "import_repo"
	MethodImportFiles          = "import_files"
	MethodParseSymbol          = "parse_symbol"
	MethodAnalyzeSymbol        = "analyze_symbol"
	MethodResolveAndExtract    = "resolve_and_extract" // alias of analyze_symbol
	MethodExtractContract      = "extract_contract"    // analyze_symbol, contract only
	MethodProjectContainer     = "project_container"
	MethodValidateScoped       = "validate_scoped"
	MethodImpacted             = "impacted"
	MethodComputeDerivedWrites = "compute_derived_writes"
	MethodClassifyCompat       = "classify_compat"
	MethodRenameSymbolBody     = "rename_symbol_body"
	MethodPlanMoveContainers   = "plan_move_containers"
)

// Methods lists every method the server answers, in a stable order (reported by `initialize`).
var Methods = []string{
	MethodInitialize, MethodShutdown,
	MethodImportRepo, MethodImportFiles, MethodParseSymbol,
	MethodAnalyzeSymbol, MethodResolveAndExtract, MethodExtractContract,
	MethodProjectContainer, MethodValidateScoped, MethodImpacted,
	MethodComputeDerivedWrites, MethodClassifyCompat,
	MethodRenameSymbolBody, MethodPlanMoveContainers,
}

// Request is one inbound line. Params stays raw until the method is known.
type Request struct {
	JSONRPC string          `json:"jsonrpc,omitempty"`
	ID      uint64          `json:"id"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params,omitempty"`
}

// Response is one outbound line. Result is omitted on error; Error is omitted on success.
type Response struct {
	ID     uint64 `json:"id"`
	Ok     bool   `json:"ok"`
	Result any    `json:"result,omitempty"`
	Error  string `json:"error,omitempty"`
}

// InitializeParams is accepted (all optional) by `initialize`.
type InitializeParams struct {
	RepoRoot string `json:"repo_root,omitempty"`
}

// InitializeResult describes the adapter.
type InitializeResult struct {
	Name            string        `json:"name"`
	Version         string        `json:"version"`
	Language        string        `json:"language"`
	ProtocolVersion string        `json:"protocol_version"`
	Soundness       SoundnessMode `json:"soundness"`
	Methods         []string      `json:"methods"`
	// Backends names which backend roles are registered (e.g. "extract", "check").
	Backends []string `json:"backends"`
}

// ImportRepoParams: `import_repo {repo_root}` -> Snapshot.
type ImportRepoParams struct {
	RepoRoot string   `json:"repo_root"`
	Files    []string `json:"files"`
}

// ImportFilesParams: `import_files {repo_root, files}` -> Snapshot (repo-relative paths).
type ImportFilesParams struct {
	RepoRoot       string   `json:"repo_root"`
	Files          []string `json:"files"`
	WorkspaceFiles []string `json:"workspace_files"`
}

// ParseSymbolParams: `parse_symbol {body}` -> ParsedSymbol.
type ParseSymbolParams struct {
	Body string `json:"body"`
}

// AnalyzeSymbolParams: `analyze_symbol {snapshot, symbol_id}` -> SymbolAnalysis. The snapshot
// already contains the (edited) symbol.
type AnalyzeSymbolParams struct {
	Snapshot Snapshot `json:"snapshot"`
	SymbolID SymbolID `json:"symbol_id"`
}

// ExtractContractResult: `extract_contract` -> {contract}.
type ExtractContractResult struct {
	Contract Contract `json:"contract"`
}

// ProjectContainerParams: `project_container {snapshot, container_id}` -> ProjectedContainer.
type ProjectContainerParams struct {
	Snapshot    Snapshot    `json:"snapshot"`
	ContainerID ContainerID `json:"container_id"`
}

// ValidateScopedParams: `validate_scoped {snapshot, to_check}` -> ValidateScopedResult.
type ValidateScopedParams struct {
	Snapshot Snapshot   `json:"snapshot"`
	ToCheck  []SymbolID `json:"to_check"`
}

// ValidateScopedResult: empty Diagnostics means the overlay is valid.
type ValidateScopedResult struct {
	Diagnostics []Diagnostic  `json:"diagnostics"`
	Engine      string        `json:"engine"`
	Soundness   SoundnessMode `json:"soundness"`
}

// ImpactedParams: `impacted {snapshot, target}` -> ImpactedResult.
type ImpactedParams struct {
	Snapshot Snapshot `json:"snapshot"`
	Target   SymbolID `json:"target"`
}

// ImpactedResult lists the symbols whose validity may depend on the target.
type ImpactedResult struct {
	Impacted []SymbolID `json:"impacted"`
}

// ComputeDerivedWritesParams: `compute_derived_writes {snapshot, writes}`.
type ComputeDerivedWritesParams struct {
	Snapshot Snapshot                   `json:"snapshot"`
	Writes   map[SymbolID]SymbolVersion `json:"writes"`
}

// ComputeDerivedWritesResult carries extra symbol updates implied by the writes.
type ComputeDerivedWritesResult struct {
	DerivedWrites map[SymbolID]SymbolVersion `json:"derived_writes"`
}

// ClassifyCompatParams: `classify_compat {old, new}` -> ClassifyCompatResult.
type ClassifyCompatParams struct {
	Old Contract `json:"old"`
	New Contract `json:"new"`
}

// ClassifyCompatResult wraps the classification.
type ClassifyCompatResult struct {
	Compat CompatClass `json:"compat"`
}

// RenameSymbolBodyParams: `rename_symbol_body {body, old_name, new_name, is_definition}`.
type RenameSymbolBodyParams struct {
	Body         string `json:"body"`
	OldName      string `json:"old_name"`
	NewName      string `json:"new_name"`
	IsDefinition bool   `json:"is_definition"`
}

// RenameSymbolBodyResult: the rewritten body and how many identifier tokens changed.
type RenameSymbolBodyResult struct {
	Body         string `json:"body"`
	Replacements uint64 `json:"replacements"`
}

// PlanMoveContainersParams: `plan_move_containers {snapshot, moves}` -> MovePlan. The WHOLE
// snapshot is sent (callers of a moved container can live anywhere).
type PlanMoveContainersParams struct {
	Snapshot Snapshot               `json:"snapshot"`
	Moves    []ContainerMoveRequest `json:"moves"`
}

// ---------------------------------------------------------------------------------------------
// Backend interfaces (implemented by sibling packages, registered via registry.go)
// ---------------------------------------------------------------------------------------------

// Extractor is implemented by `internal/extract`: walk/parse Go sources into a Snapshot.
//
// ImportRepo walks repoRoot (respecting .gitignore; skipping vendor, testdata-only trees, .git,
// node_modules, target, dist), producing one Container per `.go` file and one SymbolVersion per
// top-level declaration with `SymVer == 0`, docs, refs and contracts filled, all hashes computed
// (see Rehash helpers in hash.go) and Snapshot.ComputeID called. ImportFiles does the same for
// the given repo-relative paths only. ParseSymbol inspects one declaration body.
type Extractor interface {
	ImportRepo(repoRoot string, files []string) (*Snapshot, error)
	ImportFiles(repoRoot string, relPaths, workspaceFiles []string) (*Snapshot, error)
	ParseSymbol(body string) (*ParsedSymbol, error)
}

// ContractEngine is implemented by `internal/contract`: the canonical API surface of a
// declaration (signature/type/exported shape, never the function body) and compat classes.
type ContractEngine interface {
	// Surface returns the canonical contract surface of one declaration body. Wrap it with
	// NewContract(Language, surface).
	Surface(body, kind, displayName string) (string, error)
	// ClassifyCompat compares two contracts of the same symbol.
	ClassifyCompat(old, new Contract) CompatClass
}

// RefAnalyzer is implemented by `internal/refs`: dependency edges of one symbol.
type RefAnalyzer interface {
	// AnalyzeSymbol re-extracts refs, contract and doc of snap.Symbols[symbolID].
	AnalyzeSymbol(snap *Snapshot, symbolID SymbolID) (*SymbolAnalysis, error)
}

// Impacter optionally overrides reverse impact. When none is registered (and the RefAnalyzer
// does not implement it) the server uses DefaultImpacted.
type Impacter interface {
	Impacted(snap *Snapshot, target SymbolID) ([]SymbolID, error)
}

// Checker is implemented by `internal/check`: project the overlay into an isolated mirror
// (never touching the real repo), type-check it, and return symbol-attributed diagnostics.
// Returning an error fails closed (the core rejects the commit).
type Checker interface {
	ValidateScoped(snap *Snapshot, toCheck []SymbolID) ([]Diagnostic, error)
}

// DerivedWriter optionally computes symbol updates implied by a set of writes. When none is
// registered the server replies with no derived writes.
type DerivedWriter interface {
	ComputeDerivedWrites(snap *Snapshot, writes map[SymbolID]SymbolVersion) (map[SymbolID]SymbolVersion, error)
}

// Projector is implemented by `internal/project`: render a container back to gofmt-stable
// source. Untouched members must round-trip byte-for-byte.
type Projector interface {
	ProjectContainer(snap *Snapshot, containerID ContainerID) (*ProjectedContainer, error)
}

// Renamer is implemented by `internal/rename`: token-aware rename inside one body (identifier
// tokens only; never strings, comments or longer identifiers).
type Renamer interface {
	RenameSymbolBody(body, oldName, newName string, isDefinition bool) (newBody string, replacements uint64, err error)
}

// MovePlanner is optionally implemented by `internal/rename` (file/package moves with import
// path rewrites).
type MovePlanner interface {
	PlanMoveContainers(snap *Snapshot, moves []ContainerMoveRequest) (*MovePlan, error)
}

// ---------------------------------------------------------------------------------------------
// serde-compatible JSON encoding (nil slices/maps become [] / {})
// ---------------------------------------------------------------------------------------------

// MarshalJSON never emits `"refs": null`.
func (sv SymbolVersion) MarshalJSON() ([]byte, error) {
	type wire SymbolVersion
	w := wire(sv)
	if w.Refs == nil {
		w.Refs = []DependencyEdge{}
	}
	return json.Marshal(w)
}

// MarshalJSON never emits null members / dep_order / external_imports.
func (c Container) MarshalJSON() ([]byte, error) {
	type wire Container
	w := wire(c)
	if w.Members == nil {
		w.Members = []SymbolID{}
	}
	if w.DepOrder == nil {
		w.DepOrder = []DepOrderEntry{}
	}
	if w.ExternalImports == nil {
		w.ExternalImports = []string{}
	}
	return json.Marshal(w)
}

// MarshalJSON never emits null symbols / containers.
func (s Snapshot) MarshalJSON() ([]byte, error) {
	type wire Snapshot
	w := wire(s)
	if w.Symbols == nil {
		w.Symbols = map[SymbolID]SymbolVersion{}
	}
	if w.Containers == nil {
		w.Containers = map[ContainerID]Container{}
	}
	return json.Marshal(w)
}

// MarshalJSON never emits null files / maps / per-file map entries.
func (p ProjectedContainer) MarshalJSON() ([]byte, error) {
	type wire ProjectedContainer
	w := wire(p)
	if w.Files == nil {
		w.Files = map[string]string{}
	}
	maps := make(map[string][]SymbolMapEntry, len(w.Maps))
	for k, v := range w.Maps {
		if v == nil {
			v = []SymbolMapEntry{}
		}
		maps[k] = v
	}
	w.Maps = maps
	return json.Marshal(w)
}

// MarshalJSON never emits `"refs": null` (a reply without refs must not read as "no edges" by
// accident; an empty list is an explicit statement).
func (a SymbolAnalysis) MarshalJSON() ([]byte, error) {
	type wire SymbolAnalysis
	w := wire(a)
	if w.Refs == nil {
		w.Refs = []DependencyEdge{}
	}
	return json.Marshal(w)
}

// MarshalJSON never emits null diagnostics.
func (r ValidateScopedResult) MarshalJSON() ([]byte, error) {
	type wire ValidateScopedResult
	w := wire(r)
	if w.Diagnostics == nil {
		w.Diagnostics = []Diagnostic{}
	}
	return json.Marshal(w)
}

// MarshalJSON never emits null impacted.
func (r ImpactedResult) MarshalJSON() ([]byte, error) {
	type wire ImpactedResult
	w := wire(r)
	if w.Impacted == nil {
		w.Impacted = []SymbolID{}
	}
	return json.Marshal(w)
}

// MarshalJSON never emits null derived_writes.
func (r ComputeDerivedWritesResult) MarshalJSON() ([]byte, error) {
	type wire ComputeDerivedWritesResult
	w := wire(r)
	if w.DerivedWrites == nil {
		w.DerivedWrites = map[SymbolID]SymbolVersion{}
	}
	return json.Marshal(w)
}
