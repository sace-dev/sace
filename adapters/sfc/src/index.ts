import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import * as readline from "node:readline";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  SFC_DIALECTS,
  SFC_EXTENSIONS,
  dialectOfLanguage,
  dialectOfPath,
  isSfcDialectId,
} from "./protocol.js";
import type {
  AdapterRequest,
  AdapterResponse,
  CompatClass,
  Container,
  Contract,
  DisposeFn,
  ParsedSymbol,
  RequestId,
  SfcContext,
  SfcDialect,
  SfcDialectId,
  SfcModules,
  Snapshot,
  SymbolVersion,
} from "./protocol.js";

/**
 * SACE Single-File Component LanguageAdapter sidecar (`.vue`, `.svelte`, `.astro`).
 *
 * Usage (one sidecar per SACE language, so the polyglot router can route by `language`):
 *
 *     sace-sgp --adapter 'vue=["node","adapters/sfc/dist/index.js","--dialect","vue"]' \
 *              --adapter 'svelte=["node","adapters/sfc/dist/index.js","--dialect","svelte"]' \
 *              --adapter 'astro=["node","adapters/sfc/dist/index.js","--dialect","astro"]'
 *
 * Without `--dialect` (or `$SACE_SFC_DIALECTS=vue,svelte`) one process serves all three. This
 * file only frames, validates and dispatches: dialect parsing lives in `vue.ts` / `svelte.ts` /
 * `astro.ts`, scoped checks in `check.ts`, projection in `project.ts`, renames in `rename.ts`
 * (contracts in `protocol.ts`). Those modules are loaded at startup; a missing one only fails
 * the methods that need it.
 */

export interface AdapterOptions {
  /** Dialects this process serves, in `SFC_DIALECTS` order, deduplicated, non-empty. */
  active: SfcDialectId[];
  /** `$SACE_REPO_ROOT`, used when a request carries no `repo_root`. */
  repoRoot: string | null;
}

const VCS_METADATA = new Set([".git", ".hg", ".svn"]);
const PACKAGE_DIRS = new Set(["node_modules", ".pnpm-store", "__pycache__", ".terraform", ".terragrunt-cache"]);

const MODULE_EXPORTS = {
  vue: "vueDialect",
  svelte: "svelteDialect",
  astro: "astroDialect",
} as const satisfies Record<SfcDialectId, string>;

function parseDialectList(raw: string, origin: string): SfcDialectId[] {
  const out: SfcDialectId[] = [];
  for (const part of raw.split(",")) {
    const id = part.trim().toLowerCase();
    if (!id) continue;
    if (id === "all") {
      out.push(...SFC_DIALECTS);
      continue;
    }
    if (!isSfcDialectId(id)) {
      throw new Error(`${origin}: unknown SFC dialect \`${id}\` (expected ${SFC_DIALECTS.join(", ")} or all)`);
    }
    out.push(id);
  }
  return out;
}

/** Parse `--dialect <list>` / `--dialect=<list>` (repeatable), then `$SACE_SFC_DIALECTS`. */
export function parseOptions(argv: readonly string[], env: NodeJS.ProcessEnv): AdapterOptions {
  const picked: SfcDialectId[] = [];
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "--dialect" || arg === "--dialects") {
      const value = argv[i + 1];
      if (value === undefined) throw new Error(`${arg} requires a value`);
      picked.push(...parseDialectList(value, arg));
      i++;
    } else if (arg.startsWith("--dialect=") || arg.startsWith("--dialects=")) {
      picked.push(...parseDialectList(arg.slice(arg.indexOf("=") + 1), "--dialect"));
    }
  }
  if (picked.length === 0 && env["SACE_SFC_DIALECTS"]) {
    picked.push(...parseDialectList(env["SACE_SFC_DIALECTS"], "SACE_SFC_DIALECTS"));
  }
  const set = new Set(picked.length > 0 ? picked : SFC_DIALECTS);
  const repoRoot = env["SACE_REPO_ROOT"];
  return {
    active: SFC_DIALECTS.filter((d) => set.has(d)),
    repoRoot: repoRoot ? path.resolve(repoRoot) : null,
  };
}

function errorText(err: unknown): string {
  return err instanceof Error ? (err.stack ?? err.message) : String(err);
}

function isModuleNotFound(err: unknown, url: string): boolean {
  const e = err as { code?: unknown; message?: unknown; url?: unknown };
  if (e?.code !== "ERR_MODULE_NOT_FOUND") return false;
  // Only "this module file is absent", never "this module imports something absent".
  return e.url === url || (typeof e.message === "string" && e.message.includes(fileURLToPath(url)));
}

async function loadModule(
  file: string,
  loadErrors: Record<string, string>,
): Promise<Record<string, unknown> | null> {
  const url = new URL(`./${file}`, import.meta.url).href;
  try {
    return (await import(url)) as Record<string, unknown>;
  } catch (err) {
    loadErrors[file] = isModuleNotFound(err, url) ? `module ${file} is not built` : errorText(err);
    return null;
  }
}

function pickFn<T>(mod: Record<string, unknown> | null, name: string, file: string, errs: Record<string, string>): T | undefined {
  if (!mod) return undefined;
  const fn = mod[name];
  if (typeof fn === "function") return fn as T;
  errs[file] = `module ${file} does not export function \`${name}\``;
  return undefined;
}

function isDialect(value: unknown, id: SfcDialectId): value is SfcDialect {
  const d = value as Partial<SfcDialect> | null;
  return (
    !!d &&
    d.id === id &&
    typeof d.splitBlocks === "function" &&
    typeof d.importFiles === "function" &&
    typeof d.parseSymbol === "function" &&
    typeof d.analyzeSymbol === "function"
  );
}

/** Load the active dialect modules plus `check.js`, `project.js`, `rename.js` next to this file. */
export async function loadModules(active: readonly SfcDialectId[]): Promise<SfcModules> {
  const loadErrors: Record<string, string> = {};
  const disposers: DisposeFn[] = [];
  const dialects: Partial<Record<SfcDialectId, SfcDialect>> = {};
  const collectDispose = (mod: Record<string, unknown> | null): void => {
    if (mod && typeof mod["dispose"] === "function") disposers.push(mod["dispose"] as DisposeFn);
  };

  for (const id of active) {
    const file = `${id}.js`;
    const mod = await loadModule(file, loadErrors);
    if (!mod) continue;
    collectDispose(mod);
    const exported = mod[MODULE_EXPORTS[id]];
    if (isDialect(exported, id)) {
      dialects[id] = exported;
    } else {
      loadErrors[file] = `module ${file} does not export a valid \`${MODULE_EXPORTS[id]}: SfcDialect\` with id "${id}"`;
    }
  }

  const check = await loadModule("check.js", loadErrors);
  const project = await loadModule("project.js", loadErrors);
  const rename = await loadModule("rename.js", loadErrors);
  for (const mod of [check, project, rename]) collectDispose(mod);

  const modules: SfcModules = { dialects, disposers, loadErrors };
  const validateScoped = pickFn<SfcModules["validateScoped"]>(check, "validateScoped", "check.js", loadErrors);
  const projectContainer = pickFn<SfcModules["projectContainer"]>(project, "projectContainer", "project.js", loadErrors);
  const renameSymbolBody = pickFn<SfcModules["renameSymbolBody"]>(rename, "renameSymbolBody", "rename.js", loadErrors);
  if (validateScoped) modules.validateScoped = validateScoped;
  if (projectContainer) modules.projectContainer = projectContainer;
  if (renameSymbolBody) modules.renameSymbolBody = renameSymbolBody;
  return modules;
}

// ── Repo discovery and snapshot merging ─────────────────────────────────────────────────────────

/**
 * Repo-relative POSIX paths of every file under `repoRoot` owned by one of `active`, sorted.
 * Standalone fallback when the SACE host does not supply the repository manifest.
 */
export function discoverFiles(repoRoot: string, active: readonly SfcDialectId[]): string[] {
  const wanted = new Set(active);
  const out: string[] = [];
  const walk = (absDir: string, relDir: string): void => {
    let entries: fs.Dirent[];
    try {
      entries = fs.readdirSync(absDir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const name = entry.name;
      const rel = relDir ? `${relDir}/${name}` : name;
      if (entry.isDirectory()) {
        if (VCS_METADATA.has(name.toLowerCase()) || PACKAGE_DIRS.has(name) || (name === "cache" && path.basename(absDir) === ".yarn")) continue;
        walk(path.join(absDir, name), rel);
      } else if (entry.isFile()) {
        const dialect = dialectOfPath(name);
        if (dialect && wanted.has(dialect)) out.push(rel);
      }
    }
  };
  walk(repoRoot, "");
  return out.sort();
}

function sha256Hex(text: string): string {
  return createHash("sha256").update(text).digest("hex");
}

/** Same root hash as the TS adapter: sorted `(symbol_id, version_hash)` + `(container_id, container_hash)`. */
export function computeSnapshotId(
  symbols: Record<string, SymbolVersion>,
  containers: Record<string, Container>,
): string {
  const symRoots = Object.keys(symbols)
    .sort()
    .map((id) => [id, symbols[id]!.version_hash]);
  const ctrRoots = Object.keys(containers)
    .sort()
    .map((id) => [id, containers[id]!.container_hash]);
  return sha256Hex(JSON.stringify([symRoots, ctrRoots]));
}

/** Merge per-dialect snapshots; a duplicate symbol / container id across dialects is an error. */
export function mergeSnapshots(parts: readonly Snapshot[]): Snapshot {
  const symbols: Record<string, SymbolVersion> = {};
  const containers: Record<string, Container> = {};
  for (const part of parts) {
    for (const [id, sv] of Object.entries(part.symbols ?? {})) {
      if (id in symbols) throw new Error(`duplicate symbol id across SFC dialects: ${id}`);
      symbols[id] = sv;
    }
    for (const [id, ctr] of Object.entries(part.containers ?? {})) {
      if (id in containers) throw new Error(`duplicate container id across SFC dialects: ${id}`);
      containers[id] = ctr;
    }
  }
  return { snapshot_id: computeSnapshotId(symbols, containers), symbols, containers };
}

/** Generic reverse-impact: live symbols with a resolved edge to `target`, or whose parent it is. */
export function impactedBy(snapshot: Snapshot, target: string): string[] {
  const out: string[] = [];
  for (const sv of Object.values(snapshot.symbols)) {
    if (!sv.alive) continue;
    if (sv.parent_id === target || sv.refs.some((e) => e.to === target && e.kind !== "Unresolved")) {
      out.push(sv.symbol_id);
    }
  }
  return out.sort();
}

// ── Dispatch ────────────────────────────────────────────────────────────────────────────────────

class RequestError extends Error {}

function requireString(params: Record<string, unknown>, key: string): string {
  const v = params[key];
  if (typeof v !== "string") throw new RequestError(`missing string param \`${key}\``);
  return v;
}

function requireSnapshot(params: Record<string, unknown>): Snapshot {
  const s = params["snapshot"] as Snapshot | undefined;
  if (!s || typeof s !== "object" || typeof s.symbols !== "object" || typeof s.containers !== "object") {
    throw new RequestError("missing param `snapshot`");
  }
  return s;
}

function requireStringArray(params: Record<string, unknown>, key: string): string[] {
  const v = params[key] ?? [];
  if (!Array.isArray(v)) throw new RequestError(`param \`${key}\` must be an array of strings`);
  return v.map(String);
}

export type Handler = (req: AdapterRequest) => AdapterResponse;

/** Build the synchronous request handler over loaded `modules`. Never throws. */
export function createHandler(modules: SfcModules, options: AdapterOptions): Handler {
  const ctxFor = (repoRoot: string | null): SfcContext => ({
    repoRoot,
    active: options.active,
    dialects: modules.dialects,
  });
  const baseCtx = ctxFor(options.repoRoot);

  const unavailable = (what: string, file: string): RequestError =>
    new RequestError(`SFC adapter: ${what} is unavailable${modules.loadErrors[file] ? `: ${modules.loadErrors[file]}` : ` (${file} not loaded)`}`);

  const dialect = (id: SfcDialectId): SfcDialect => {
    if (!options.active.includes(id)) {
      throw new RequestError(`SFC adapter: dialect \`${id}\` is not served by this process (active: ${options.active.join(", ")})`);
    }
    const d = modules.dialects[id];
    if (!d) throw unavailable(`dialect \`${id}\``, `${id}.js`);
    return d;
  };

  const dialectOfSymbol = (snapshot: Snapshot, symbolId: string): SfcDialectId => {
    const sv = snapshot.symbols[symbolId];
    if (!sv) throw new RequestError(`unknown symbol_id: ${symbolId}`);
    const byLang = dialectOfLanguage(sv.language);
    const byPath = dialectOfPath(snapshot.containers[sv.container_id]?.path_meta ?? "");
    const id = byLang ?? byPath;
    if (!id) throw new RequestError(`symbol ${symbolId} (language \`${sv.language}\`) is not an SFC symbol`);
    return id;
  };

  /** Explicit `language` hint, else the single active dialect, else `null`. */
  const hintedDialect = (params: Record<string, unknown>): SfcDialectId | null => {
    const lang = params["language"];
    if (typeof lang === "string" && lang) {
      const id = dialectOfLanguage(lang);
      if (!id) throw new RequestError(`unknown SFC language hint \`${lang}\``);
      return id;
    }
    return options.active.length === 1 ? options.active[0]! : null;
  };

  const importInto = (repoRoot: string, relPaths: readonly string[]): Snapshot => {
    const realRoot = fs.realpathSync(repoRoot);
    const byDialect = new Map<SfcDialectId, string[]>();
    for (const rel of relPaths) {
      const id = dialectOfPath(rel);
      if (!id || !options.active.includes(id)) continue;
      if (rel.includes("\\") || rel.includes(":") ||
          rel.split("/").some((part) => part === "" || part === "." || part === ".." || VCS_METADATA.has(part.toLowerCase()))) continue;
      const absolute = path.join(realRoot, rel);
      try {
        if (!fs.lstatSync(absolute).isFile() || fs.realpathSync(absolute) !== absolute) continue;
      } catch {
        continue;
      }
      const list = byDialect.get(id) ?? [];
      list.push(rel);
      byDialect.set(id, list);
    }
    const ctx = ctxFor(repoRoot);
    const parts: Snapshot[] = [];
    for (const id of options.active) {
      const files = byDialect.get(id);
      if (!files) continue;
      parts.push(dialect(id).importFiles(repoRoot, [...new Set(files)].sort(), ctx));
    }
    return mergeSnapshots(parts);
  };

  const resolveRoot = (params: Record<string, unknown>): string => {
    const raw = typeof params["repo_root"] === "string" && params["repo_root"] ? params["repo_root"] : options.repoRoot;
    if (!raw) throw new RequestError("missing param `repo_root` (and $SACE_REPO_ROOT is unset)");
    return path.resolve(raw);
  };

  const dispatch = (method: string, params: Record<string, unknown>): unknown => {
    switch (method) {
      case "describe":
        return {
          adapter: "sace-adapter-sfc",
          active: options.active,
          extensions: Object.fromEntries(options.active.map((id) => [id, SFC_EXTENSIONS[id]])),
          loaded: {
            dialects: Object.keys(modules.dialects),
            validate_scoped: !!modules.validateScoped,
            project_container: !!modules.projectContainer,
            rename_symbol_body: !!modules.renameSymbolBody,
          },
          load_errors: modules.loadErrors,
        };
      case "import_repo": {
        const root = resolveRoot(params);
        const files = params["files"] === undefined ? discoverFiles(root, options.active) : requireStringArray(params, "files");
        return importInto(root, files);
      }
      case "import_files": {
        const root = resolveRoot(params);
        const files = requireStringArray(params, "files").map((f) => f.split(path.sep).join("/").replace(/^\.\//, ""));
        return importInto(root, files);
      }
      case "parse_symbol": {
        const body = requireString(params, "body");
        const hinted = hintedDialect(params);
        if (hinted) return dialect(hinted).parseSymbol(body, baseCtx);
        // Several dialects served and no hint: first dialect that accepts the body wins.
        let first: ParsedSymbol | null = null;
        for (const id of options.active) {
          const parsed = dialect(id).parseSymbol(body, baseCtx);
          if (parsed.ok) return parsed;
          first ??= parsed;
        }
        return first ?? { ok: false, syntax_error: { line: 1, message: "no SFC dialect is active" } };
      }
      case "analyze_symbol":
      case "resolve_and_extract": {
        const snapshot = requireSnapshot(params);
        const symbolId = requireString(params, "symbol_id");
        return dialect(dialectOfSymbol(snapshot, symbolId)).analyzeSymbol(snapshot, symbolId, baseCtx);
      }
      case "extract_contract": {
        const snapshot = requireSnapshot(params);
        const symbolId = requireString(params, "symbol_id");
        const analysis = dialect(dialectOfSymbol(snapshot, symbolId)).analyzeSymbol(snapshot, symbolId, baseCtx);
        return { contract: analysis.contract };
      }
      case "validate_scoped": {
        const snapshot = requireSnapshot(params);
        const toCheck = requireStringArray(params, "to_check");
        if (!modules.validateScoped) throw unavailable("validate_scoped", "check.js");
        return { diagnostics: modules.validateScoped(snapshot, toCheck, baseCtx) };
      }
      case "project_container": {
        const snapshot = requireSnapshot(params);
        const containerId = requireString(params, "container_id");
        if (!snapshot.containers[containerId]) throw new RequestError(`unknown container_id: ${containerId}`);
        if (!modules.projectContainer) throw unavailable("project_container", "project.js");
        return modules.projectContainer(snapshot, containerId, baseCtx);
      }
      case "rename_symbol_body": {
        const body = requireString(params, "body");
        const oldName = requireString(params, "old_name");
        const newName = requireString(params, "new_name");
        if (!modules.renameSymbolBody) throw unavailable("rename_symbol_body", "rename.js");
        return modules.renameSymbolBody(body, oldName, newName, Boolean(params["is_definition"]), hintedDialect(params), baseCtx);
      }
      case "impacted": {
        const snapshot = requireSnapshot(params);
        return { impacted: impactedBy(snapshot, requireString(params, "target")) };
      }
      case "classify_compat": {
        const oldC = params["old"] as Contract | undefined;
        const newC = params["new"] as Contract | undefined;
        if (!oldC || !newC) throw new RequestError("missing params `old` / `new`");
        const compat: CompatClass = oldC.contract_hash === newC.contract_hash ? "Identical" : "Breaking";
        return { compat };
      }
      case "compute_derived_writes":
        // SFC symbols carry no inferred types that other symbols' stored versions depend on.
        return { derived_writes: {} };
      case "plan_move_containers":
        // Fail closed: an empty plan would leave `import X from "./Moved.vue"` specifiers stale.
        throw new RequestError("SFC adapter: plan_move_containers is not supported yet");
      default:
        throw new RequestError(`unknown method: ${method}`);
    }
  };

  return (req) => {
    const id: RequestId = typeof req?.id === "number" || typeof req?.id === "string" ? req.id : 0;
    const envelope = req?.jsonrpc === "2.0" ? { jsonrpc: "2.0" as const, id } : { id };
    try {
      if (!req || typeof req !== "object" || typeof req.method !== "string") {
        throw new RequestError("invalid request: expected { id, method, params }");
      }
      const params = req.params && typeof req.params === "object" ? req.params : {};
      return { ...envelope, ok: true, result: dispatch(req.method, params) };
    } catch (err) {
      const error = err instanceof RequestError ? err.message : errorText(err);
      return { ...envelope, ok: false, error };
    }
  };
}

/** Handle one raw input line; returns the response line (without `\n`), or `null` for a blank line. */
export function handleLine(handler: Handler, line: string): string | null {
  const trimmed = line.trim();
  if (!trimmed) return null;
  let req: AdapterRequest;
  try {
    req = JSON.parse(trimmed) as AdapterRequest;
  } catch (err) {
    // The engine decodes `id` as u64, so a parse error answers with id 0 (never `null`).
    const res: AdapterResponse = { id: 0, ok: false, error: `parse error: ${err instanceof Error ? err.message : String(err)}` };
    return JSON.stringify(res);
  }
  return JSON.stringify(handler(req));
}

/**
 * Serve newline-delimited requests from `input` to `output`, strictly in order (the engine
 * matches responses positionally). Resolves when `input` closes, after running `modules`'
 * disposers.
 */
export function serve(
  handler: Handler,
  modules: Pick<SfcModules, "disposers">,
  input: NodeJS.ReadableStream,
  output: NodeJS.WritableStream,
): Promise<void> {
  return new Promise((resolve) => {
    const rl = readline.createInterface({ input, crlfDelay: Infinity });
    rl.on("line", (line) => {
      const out = handleLine(handler, line);
      if (out !== null) output.write(`${out}\n`);
    });
    rl.on("close", () => {
      for (const dispose of modules.disposers) {
        try {
          dispose();
        } catch (err) {
          process.stderr.write(`[sace-adapter-sfc] dispose failed: ${errorText(err)}\n`);
        }
      }
      resolve();
    });
  });
}

function isMainModule(): boolean {
  const argv1 = process.argv[1];
  if (!argv1) return false;
  try {
    return fs.realpathSync(fileURLToPath(import.meta.url)) === fs.realpathSync(argv1);
  } catch {
    return import.meta.url === pathToFileURL(argv1).href;
  }
}

/** Process entrypoint: parse options, load modules, serve stdin -> stdout until EOF. */
export async function main(argv: readonly string[] = process.argv.slice(2)): Promise<void> {
  const options = parseOptions(argv, process.env);
  const modules = await loadModules(options.active);
  for (const [file, msg] of Object.entries(modules.loadErrors)) {
    process.stderr.write(`[sace-adapter-sfc] ${file}: ${msg.split("\n")[0]}\n`);
  }
  await serve(createHandler(modules, options), modules, process.stdin, process.stdout);
  // The SACE client closes stdin first and SIGKILLs after a grace period: exit promptly once
  // stdout drains; the unref'd timer only fires if something (e.g. a stuck child) holds the loop.
  setTimeout(() => process.exit(0), 2000).unref();
}

if (isMainModule()) {
  main().catch((err: unknown) => {
    process.stderr.write(`[sace-adapter-sfc] fatal: ${errorText(err)}\n`);
    process.exit(1);
  });
}
