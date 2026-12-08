import * as fs from "node:fs";
import { createRequire } from "node:module";
import * as readline from "node:readline";
import { fileURLToPath } from "node:url";
import { ADAPTER_METHODS, MODULE_NAMES } from "./protocol.js";
import type {
  AdapterRequest,
  AdapterResponse,
  CompatClass,
  Contract,
  ContainerMoveRequest,
  DependencyEdge,
  InitializeResult,
  ModuleName,
  ParsedSymbol,
  QuintModules,
  Snapshot,
  SymbolAnalysis,
  SymbolVersion,
} from "./protocol.js";

/**
 * Adapter: Quint LanguageAdapter sidecar (SACE v3 §3.3, issue #9).
 *
 * A persistent stdio JSON-RPC server: one request per stdin line, one response per stdout line, in
 * request order. This file only owns the transport and dispatch; every language rule lives in an
 * owner module (`extract.ts`, `contracts.ts`, `refs.ts`, `check.ts`, `project.ts`, `rename.ts`)
 * whose exported functions are typed by the `*Module` interfaces in `protocol.ts`. Modules are loaded
 * lazily, so a method whose owner module is not built yet fails closed with a clear error instead of
 * breaking the whole sidecar.
 */
export const ADAPTER_NAME = "sace-adapter-quint";

export const ADAPTER_VERSION = "0.1.0";

export const QUINT_LANGUAGE = "quint";

/**
 * Owner-module export names accepted in place of a canonical `*Module` function name (same
 * signature, keyed `"<module>.<function>"`), so owners need no wire-named wrapper.
 */
export const EXPORT_ALIASES: Readonly<Record<string, readonly string[]>> = {
  "project.projectContainer": ["projectQuintContainer"],
  "refs.impacted": ["computeImpacted"],
};

/** Resolves an owner module, or `null` when it is not part of this build. */
export type ModuleLoader = <K extends ModuleName>(name: K) => Promise<Partial<QuintModules[K]> | null>;

/** Raised when a method's owner module (or the function it must export) is missing. */
export class MethodUnavailableError extends Error {
  constructor(method: string, module: ModuleName, fn: string) {
    super(`quint adapter: \`${method}\` needs \`${fn}\` exported from src/${module}.ts, which is not available in this build`);
    this.name = "MethodUnavailableError";
  }
}

/**
 * Default loader: dynamic `import()` of `./<name>.js` next to this file. Only a missing module file
 * maps to `null`; a module that exists but fails to load (syntax error, broken import) re-throws.
 */
export const defaultModuleLoader: ModuleLoader = async <K extends ModuleName>(
  name: K,
): Promise<Partial<QuintModules[K]> | null> => {
  const url = new URL(`./${name}.js`, import.meta.url);
  if (!fs.existsSync(fileURLToPath(url))) return null;
  // Variable specifier: owner modules are optional at compile time.
  const specifier: string = url.href;
  return (await import(specifier)) as Partial<QuintModules[K]>;
};

/** Version of the installed `@informalsystems/quint` package, or `null` when it cannot be found. */
export function quintVersion(): string | null {
  try {
    const require = createRequire(import.meta.url);
    const pkg = require("@informalsystems/quint/package.json") as { version?: unknown };
    return typeof pkg.version === "string" ? pkg.version : null;
  } catch {
    return null;
  }
}

/** Conservative compat fallback while `contracts.ts` is absent: equal face or breaking. */
export function fallbackClassifyCompat(oldContract: Contract, newContract: Contract): CompatClass {
  if (oldContract.contract_hash === newContract.contract_hash) return "Identical";
  if (oldContract.language === newContract.language && oldContract.surface === newContract.surface) {
    return "Identical";
  }
  return "Breaking";
}

/**
 * Reverse-impact fallback while `refs.ts` is absent: live symbols with a resolved edge to `target`
 * plus its structural children (the same rule `sace-adapter-stdio` applies to huge snapshots).
 */
export function fallbackImpacted(snapshot: Snapshot, target: string): string[] {
  const out: string[] = [];
  for (const sv of Object.values(snapshot.symbols ?? {})) {
    if (!sv.alive || sv.symbol_id === target) continue;
    const refersTo = sv.refs.some((e) => e.to === target && e.kind !== "Unresolved");
    if (refersTo || sv.parent_id === target) out.push(sv.symbol_id);
  }
  return out.sort();
}

function str(params: Record<string, unknown>, key: string): string {
  const v = params[key];
  return v === undefined || v === null ? "" : String(v);
}

function strList(params: Record<string, unknown>, key: string): string[] {
  const v = params[key];
  return Array.isArray(v) ? v.map(String) : [];
}

function snapshotParam(params: Record<string, unknown>): Snapshot {
  const s = params["snapshot"];
  if (!s || typeof s !== "object") throw new Error("missing `snapshot` param");
  return s as Snapshot;
}

/** The dispatcher: owner-module lookup (cached) + one `switch` arm per wire method. */
export class QuintAdapterServer {
  private readonly loader: ModuleLoader;
  private readonly cache: Map<ModuleName, Promise<Partial<QuintModules[ModuleName]> | null>> = new Map();

  constructor(loader: ModuleLoader = defaultModuleLoader) {
    this.loader = loader;
  }

  /** Load (once) an owner module; `null` when absent. */
  module<K extends ModuleName>(name: K): Promise<Partial<QuintModules[K]> | null> {
    let p = this.cache.get(name);
    if (!p) {
      p = this.loader(name);
      this.cache.set(name, p);
    }
    return p as Promise<Partial<QuintModules[K]> | null>;
  }

  /** Function `fn` of owner module `name`, or `undefined` when either is missing. */
  async optional<K extends ModuleName, F extends keyof QuintModules[K]>(
    name: K,
    fn: F,
  ): Promise<QuintModules[K][F] | undefined> {
    const mod = (await this.module(name)) as Record<string, unknown> | null;
    if (!mod) return undefined;
    for (const key of [String(fn), ...(EXPORT_ALIASES[`${name}.${String(fn)}`] ?? [])]) {
      const f = mod[key];
      if (typeof f === "function") return f.bind(mod) as QuintModules[K][F];
    }
    return undefined;
  }

  /** Untyped export `fn` of owner module `name` (building blocks for composed methods). */
  private async raw(name: ModuleName, fn: string): Promise<((...args: unknown[]) => unknown) | undefined> {
    const mod = (await this.module(name)) as Record<string, unknown> | null;
    const f = mod?.[fn];
    return typeof f === "function" ? (f.bind(mod) as (...args: unknown[]) => unknown) : undefined;
  }

  /**
   * `parse_symbol`: `extract.parseSymbol`, with `contract` filled from `contracts.extractContract`
   * when the extractor does not report one (same face `analyze_symbol` would compute).
   */
  async parseSymbol(method: string, body: string): Promise<ParsedSymbol> {
    const parseSymbol = await this.require(method, "extract", "parseSymbol");
    const parsed = await parseSymbol(body);
    if (parsed.ok && !parsed.contract) {
      const extractContract = await this.raw("contracts", "extractContract");
      if (extractContract) return { ...parsed, contract: (await extractContract(body)) as Contract };
    }
    return parsed;
  }

  /**
   * `analyze_symbol`: `refs.analyzeSymbol` when exported, otherwise composed from
   * `refs.extractRefs(snapshot, id).edges` + `contracts.extractContract(body)` (+ the doc reported by
   * `extract.parseSymbol`; `null` keeps the stored doc). Fails closed when a part is missing.
   */
  async analyzeSymbol(method: string, snapshot: Snapshot, symbolId: string): Promise<SymbolAnalysis> {
    const direct = await this.optional("refs", "analyzeSymbol");
    if (direct) return direct(snapshot, symbolId);
    const extractRefs = await this.raw("refs", "extractRefs");
    const extractContract = await this.raw("contracts", "extractContract");
    if (!extractRefs) throw new MethodUnavailableError(method, "refs", "analyzeSymbol");
    if (!extractContract) throw new MethodUnavailableError(method, "contracts", "extractContract");
    const sym = snapshot.symbols[symbolId];
    if (!sym) throw new Error(`${method}: unknown symbol \`${symbolId}\``);
    const extracted = (await extractRefs(snapshot, symbolId)) as { edges?: DependencyEdge[] };
    if (!Array.isArray(extracted.edges)) throw new Error(`${method}: refs.extractRefs returned no edges`);
    const contract = (await extractContract(sym.body)) as Contract;
    let doc: string | null = null;
    const parseSymbol = await this.optional("extract", "parseSymbol");
    if (parseSymbol) {
      const parsed = await parseSymbol(sym.body);
      if (parsed.ok && typeof parsed.doc === "string") doc = parsed.doc;
    }
    return { refs: extracted.edges, contract, doc };
  }

  /** Function `fn` of owner module `name`; throws `MethodUnavailableError` (fail closed) when missing. */
  async require<K extends ModuleName, F extends keyof QuintModules[K]>(
    method: string,
    name: K,
    fn: F,
  ): Promise<QuintModules[K][F]> {
    const f = await this.optional(name, fn);
    if (f === undefined) throw new MethodUnavailableError(method, name, String(fn));
    return f;
  }

  /** `initialize`: identity, protocol and which owner modules this build ships. */
  async initialize(): Promise<InitializeResult> {
    const modules = {} as Record<ModuleName, boolean>;
    for (const name of MODULE_NAMES) modules[name] = (await this.module(name)) !== null;
    return {
      name: ADAPTER_NAME,
      version: ADAPTER_VERSION,
      language: QUINT_LANGUAGE,
      soundness_mode: "StaticSound",
      protocol: "sace-stdio-jsonrpc/2.0",
      quint_version: quintVersion(),
      file_extensions: [".qnt"],
      methods: [...ADAPTER_METHODS],
      modules,
    };
  }

  /** Route one method to its owner module and shape the reply exactly as the Rust client decodes it. */
  async dispatch(method: string, params: Record<string, unknown>): Promise<unknown> {
    switch (method) {
      case "initialize":
        return this.initialize();
      case "import_repo": {
        const importRepo = await this.require(method, "extract", "importRepo");
        return importRepo(str(params, "repo_root"), params["files"] === undefined ? undefined : strList(params, "files"));
      }
      case "import_files": {
        const importFiles = await this.require(method, "extract", "importFiles");
        return importFiles(str(params, "repo_root"), strList(params, "files"));
      }
      case "parse_symbol":
        return this.parseSymbol(method, str(params, "body"));
      case "analyze_symbol":
      case "resolve_and_extract":
        return this.analyzeSymbol(method, snapshotParam(params), str(params, "symbol_id"));
      case "extract_contract": {
        const analysis = await this.analyzeSymbol(method, snapshotParam(params), str(params, "symbol_id"));
        return { contract: analysis.contract };
      }
      case "project_container": {
        const projectContainer = await this.require(method, "project", "projectContainer");
        return projectContainer(snapshotParam(params), str(params, "container_id"));
      }
      case "validate_scoped": {
        const validateScoped = await this.require(method, "check", "validateScoped");
        const diagnostics = await validateScoped(snapshotParam(params), strList(params, "to_check"));
        return { diagnostics };
      }
      case "impacted": {
        const snapshot = snapshotParam(params);
        const target = str(params, "target");
        const impacted = await this.optional("refs", "impacted");
        return { impacted: impacted ? await impacted(snapshot, target) : fallbackImpacted(snapshot, target) };
      }
      case "compute_derived_writes": {
        const writes = (params["writes"] ?? {}) as Record<string, SymbolVersion>;
        const derive = await this.optional("contracts", "computeDerivedWrites");
        return { derived_writes: derive ? await derive(snapshotParam(params), writes) : {} };
      }
      case "classify_compat": {
        const oldC = params["old"] as Contract;
        const newC = params["new"] as Contract;
        if (!oldC || !newC) throw new Error("classify_compat needs `old` and `new` contracts");
        const classify = await this.optional("contracts", "classifyCompat");
        return { compat: classify ? await classify(oldC, newC) : fallbackClassifyCompat(oldC, newC) };
      }
      case "rename_symbol_body": {
        const renameSymbolBody = await this.require(method, "rename", "renameSymbolBody");
        return renameSymbolBody(
          str(params, "body"),
          str(params, "old_name"),
          str(params, "new_name"),
          Boolean(params["is_definition"]),
        );
      }
      case "plan_move_containers": {
        const plan = await this.require(method, "project", "planMoveContainers");
        const moves = (Array.isArray(params["moves"]) ? params["moves"] : []) as ContainerMoveRequest[];
        return plan(snapshotParam(params), moves);
      }
      default:
        throw new Error(`unknown method: ${method}`);
    }
  }

  /** Handle one decoded request; never throws (errors become `ok: false`). */
  async handleRequest(req: AdapterRequest): Promise<AdapterResponse> {
    const id = typeof req.id === "number" ? req.id : 0;
    const base: AdapterResponse = req.jsonrpc === "2.0" ? { jsonrpc: "2.0", id, ok: true } : { id, ok: true };
    try {
      const params = req.params && typeof req.params === "object" ? req.params : {};
      const result = await this.dispatch(String(req.method), params);
      return { ...base, result: result ?? null };
    } catch (err) {
      const error =
        err instanceof MethodUnavailableError
          ? err.message
          : err instanceof Error
            ? err.stack ?? err.message
            : String(err);
      return { ...base, ok: false, error };
    }
  }

  /** Handle one raw stdin line; `null` for blank lines. Malformed JSON answers with `id: 0`. */
  async handleLine(line: string): Promise<AdapterResponse | null> {
    const trimmed = line.trim();
    if (!trimmed) return null;
    let req: AdapterRequest;
    try {
      req = JSON.parse(trimmed) as AdapterRequest;
    } catch (err) {
      return { id: 0, ok: false, error: `invalid JSON request: ${err instanceof Error ? err.message : String(err)}` };
    }
    if (!req || typeof req !== "object" || Array.isArray(req)) {
      return { id: 0, ok: false, error: "invalid request: expected a JSON object" };
    }
    return this.handleRequest(req);
  }
}

/**
 * Run the stdio loop: requests are processed strictly one after another so responses keep request
 * order (`sace-adapter-stdio` matches replies by order). Resolves once `input` closes and every
 * pending response has been written.
 */
export function serve(
  input: NodeJS.ReadableStream,
  output: NodeJS.WritableStream,
  server: QuintAdapterServer = new QuintAdapterServer(),
): Promise<void> {
  const rl = readline.createInterface({ input, crlfDelay: Infinity });
  let chain: Promise<void> = Promise.resolve();
  rl.on("line", (line) => {
    chain = chain.then(async () => {
      const res = await server.handleLine(line);
      if (res) output.write(`${JSON.stringify(res)}\n`);
    });
  });
  return new Promise((resolve) => {
    rl.on("close", () => {
      void chain.then(resolve);
    });
  });
}

function isMainModule(): boolean {
  const argv1 = process.argv[1];
  if (!argv1) return false;
  try {
    return fs.realpathSync(fileURLToPath(import.meta.url)) === fs.realpathSync(argv1);
  } catch {
    return import.meta.url === `file://${argv1}`;
  }
}

if (isMainModule()) {
  // The SACE client closes stdin first (EOF) and only SIGKILLs after a grace period: finish the
  // in-flight request, then exit. The unref'd timer only fires if something keeps the loop alive.
  void serve(process.stdin, process.stdout).then(() => {
    setTimeout(() => process.exit(0), 2000).unref();
  });
}

