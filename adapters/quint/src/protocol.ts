/**
 * SACE stdio JSON-RPC wire types for the Quint LanguageAdapter sidecar (spec §3.1).
 *
 * Wire types match `crates/sace-model/src/lib.rs` and `crates/sace-engine/src/adapter.rs` 1:1 (same
 * shapes as `adapters/ts/src/protocol.ts`). The envelope is newline-delimited JSON on stdin/stdout:
 * one request object per line, exactly one response line per request, in request order.
 */

export type EdgeKind =
  | "Calls"
  | "References"
  | "TypeRef"
  | "Instantiates"
  | "ChildOf"
  | "Implements"
  | "Extends"
  | "TraitImpl"
  | "DerivesContract"
  | "CrossLangContract"
  | "Unresolved";

export interface DependencyEdge {
  to: string;
  kind: EdgeKind;
}

export interface Contract {
  contract_hash: string;
  language: string;
  surface: string;
}

export interface SymbolVersion {
  symbol_id: string;
  alive: boolean;
  language: string;
  kind: string;
  display_name: string;
  namespace: string;
  container_id: string;
  parent_id: string | null;
  visibility: string;
  body: string;
  doc: string;
  contract: Contract;
  refs: DependencyEdge[];
  order_rank: number;
  body_hash: string;
  version_hash: string;
  body_commit: string;
  meta_commit: string;
  last_commit: string;
  sym_ver: number;
  /** 1-based declaration line in the imported file (location metadata only; in no hash). */
  source_line?: number;
}

export interface DepOrderEntry {
  container_id: string;
  side_effect_only: boolean;
}

export interface Container {
  container_id: string;
  language: string;
  kind: string;
  path_meta: string;
  members: string[];
  dep_order: DepOrderEntry[];
  external_imports?: string[];
  ordering_sensitive: boolean;
  order_ver: number;
  container_hash: string;
}

export interface Snapshot {
  snapshot_id: string;
  symbols: Record<string, SymbolVersion>;
  containers: Record<string, Container>;
}

export interface Diagnostic {
  symbol_id: string;
  line: number;
  message: string;
  suggestion: string | null;
}

export interface SymbolMapEntry {
  start_byte: number;
  end_byte: number;
  symbol_id: string | null;
  line_offset: number;
}

export interface ProjectedContainer {
  files: Record<string, string>;
  maps: Record<string, SymbolMapEntry[]>;
}

/** `SoundnessMode` (adapter.rs): Quint is statically typed and effect-checked. */
export type SoundnessMode = "StaticSound" | "DynamicPartial";

/** `CompatClass` (adapter.rs). */
export type CompatClass = "Identical" | "Compatible" | "Breaking" | "Unknown";

/** `SyntaxError` (adapter.rs): 1-based line within the parsed body. */
export interface SyntaxError {
  line: number;
  message: string;
}

/** `ParsedSymbol` (adapter.rs): reply of `parse_symbol`. */
export interface ParsedSymbol {
  ok: boolean;
  kind?: string | null;
  namespace?: string | null;
  display_name?: string | null;
  visibility?: string | null;
  contract?: Contract | null;
  doc?: string | null;
  syntax_error?: SyntaxError | null;
}

/** Reply of `analyze_symbol` / `resolve_and_extract`. `doc: null` keeps the stored doc. */
export interface SymbolAnalysis {
  refs: DependencyEdge[];
  contract: Contract;
  doc?: string | null;
}

/** `ContainerMoveRequest` (adapter.rs). */
export interface ContainerMoveRequest {
  from_path: string;
  to_path: string;
}

export interface SymbolRewrite {
  symbol_id: string;
  body: string;
}

export interface ContainerRename {
  from_path: string;
  to_path: string;
  external_imports?: string[] | null;
  symbol_rewrites?: SymbolRewrite[];
}

export interface FileRewrite {
  path: string;
  external_imports?: string[] | null;
  symbol_rewrites?: SymbolRewrite[];
}

export interface ExternalFileEdit {
  path: string;
  line?: number;
  before?: string;
  after?: string;
  reason?: string;
}

export interface DynamicStringWarning {
  path: string;
  line?: number;
  snippet?: string;
  reason?: string;
}

export interface RuntimePersistenceWarning {
  symbol: string;
  kind?: string;
  reason?: string;
  suggestion?: string;
}

/** `MovePlan` (adapter.rs): reply of `plan_move_containers`. */
export interface MovePlan {
  container_renames: ContainerRename[];
  file_rewrites: FileRewrite[];
  external_file_edits: ExternalFileEdit[];
  dynamic_string_warnings: DynamicStringWarning[];
  runtime_persistence_warnings: RuntimePersistenceWarning[];
}

/** Reply of `rename_symbol_body`. */
export interface RenameResult {
  body: string;
  replacements: number;
}

/** Every method the Quint sidecar answers (aliases included). */
export const ADAPTER_METHODS: readonly string[] = [
  "initialize",
  "import_repo",
  "import_files",
  "parse_symbol",
  "analyze_symbol",
  "resolve_and_extract",
  "extract_contract",
  "project_container",
  "validate_scoped",
  "impacted",
  "compute_derived_writes",
  "classify_compat",
  "rename_symbol_body",
  "plan_move_containers",
];

export type AdapterMethod =
  | "initialize"
  | "import_repo"
  | "import_files"
  | "parse_symbol"
  | "analyze_symbol"
  | "resolve_and_extract"
  | "extract_contract"
  | "project_container"
  | "validate_scoped"
  | "impacted"
  | "compute_derived_writes"
  | "classify_compat"
  | "rename_symbol_body"
  | "plan_move_containers";

/**
 * One request line. `crates/sace-adapter-stdio` sends `{id, method, params}`; a JSON-RPC 2.0 client
 * may add `"jsonrpc": "2.0"`. Snapshot-carrying methods receive `{snapshot, ...rest}` in `params`.
 */
export interface AdapterRequest {
  jsonrpc?: "2.0";
  id: number;
  method: AdapterMethod;
  params: Record<string, unknown>;
}

/**
 * One response line. `ok` + string `error` is what `sace-adapter-stdio::RpcResponse` decodes;
 * `jsonrpc` is echoed for JSON-RPC 2.0 clients and ignored by the Rust side.
 */
export interface AdapterResponse {
  jsonrpc?: "2.0";
  id: number;
  ok: boolean;
  result?: unknown;
  error?: string;
}

/** Reply of `initialize`: identity + which owner modules are present in this build. */
export interface InitializeResult {
  name: string;
  version: string;
  language: string;
  soundness_mode: SoundnessMode;
  protocol: string;
  quint_version: string | null;
  file_extensions: string[];
  methods: string[];
  modules: Record<ModuleName, boolean>;
}

/** Value or promise: owner modules may shell out to the Quint toolchain asynchronously. */
export type MaybePromise<T> = T | Promise<T>;

/** `extract.ts`: whole-repo / incremental import and single-declaration parsing. */
export interface ExtractModule {
  importRepo(repoRoot: string, files?: string[]): MaybePromise<Snapshot>;
  importFiles(repoRoot: string, files: string[]): MaybePromise<Snapshot>;
  parseSymbol(body: string): MaybePromise<ParsedSymbol>;
}

/** `contracts.ts`: contract faces, compatibility and derived (inferred) contract writes. */
export interface ContractsModule {
  classifyCompat(oldContract: Contract, newContract: Contract): MaybePromise<CompatClass>;
  computeDerivedWrites(
    snapshot: Snapshot,
    writes: Record<string, SymbolVersion>,
  ): MaybePromise<Record<string, SymbolVersion>>;
}

/** `refs.ts`: per-symbol edge + contract re-extraction and exact reverse impact. */
export interface RefsModule {
  analyzeSymbol(snapshot: Snapshot, symbolId: string): MaybePromise<SymbolAnalysis>;
  impacted(snapshot: Snapshot, target: string): MaybePromise<string[]>;
}

/** `check.ts`: scoped `quint typecheck` over the overlay; empty array means valid. */
export interface CheckModule {
  validateScoped(snapshot: Snapshot, toCheck: string[]): MaybePromise<Diagnostic[]>;
}

/** `project.ts`: deterministic container projection and bulk container-move planning. */
export interface ProjectModule {
  projectContainer(snapshot: Snapshot, containerId: string): MaybePromise<ProjectedContainer>;
  planMoveContainers(snapshot: Snapshot, moves: ContainerMoveRequest[]): MaybePromise<MovePlan>;
}

/** `rename.ts`: token-aware identifier rename inside one body / import line. */
export interface RenameModule {
  renameSymbolBody(
    body: string,
    oldName: string,
    newName: string,
    isDefinition: boolean,
  ): MaybePromise<RenameResult>;
}

/** Owner modules the dispatcher routes to, keyed by module name (file `src/<name>.ts`). */
export interface QuintModules {
  extract: ExtractModule;
  contracts: ContractsModule;
  refs: RefsModule;
  check: CheckModule;
  project: ProjectModule;
  rename: RenameModule;
}

export type ModuleName = keyof QuintModules;

export const MODULE_NAMES: readonly ModuleName[] = [
  "extract",
  "contracts",
  "refs",
  "check",
  "project",
  "rename",
];

