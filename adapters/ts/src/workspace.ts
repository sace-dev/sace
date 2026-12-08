import { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import ts from "typescript";

// ── Source file listing ─────────────────────────────────────────────────────────────────────

const VCS_METADATA = new Set([".git", ".hg", ".svn"]);
const PACKAGE_DIRS = new Set(["node_modules", ".pnpm-store", "__pycache__", ".terraform", ".terragrunt-cache"]);

const TS_SOURCE_RE = /\.(?:ts|tsx|mts|cts)$/;

const TS_DECLARATION_RE = /\.d\.(?:ts|tsx|mts|cts)$/;

/** A declaration file for an explicitly scoped dependency read. */
export function isTsDeclarationPath(p: string): boolean {
  return TS_DECLARATION_RE.test(p);
}

/** `.ts` / `.tsx` / `.mts` / `.cts`, excluding declaration files. */
export function isTsSourcePath(p: string): boolean {
  return TS_SOURCE_RE.test(p) && !isTsDeclarationPath(p);
}

const JS_SOURCE_RE = /\.(?:js|jsx|mjs|cjs)$/;

/** Plain JavaScript: `.js` / `.jsx` / `.mjs` / `.cjs`. */
export function isJsSourcePath(p: string): boolean {
  return JS_SOURCE_RE.test(p);
}

/** Every source file the adapter imports: TypeScript (no declaration files) and plain JavaScript. */
export function isSourcePath(p: string): boolean {
  return isTsSourcePath(p) || isJsSourcePath(p);
}

export function toPosix(p: string): string {
  return p.split(path.sep).join("/");
}

/**
 * `p` resolved to an absolute path, minus a Windows verbatim prefix (`\\?\C:\x` -> `C:\x`,
 * `\\?\UNC\srv\share` -> `\\srv\share`). Rust's `fs::canonicalize` produces verbatim paths and
 * hosts pass them as `repo_root`, but Node's `fs.realpathSync` throws on them
 * (`EISDIR: illegal operation on a directory, lstat 'C:'`).
 */
export function resolveRepoRoot(p: string, platform: NodeJS.Platform = process.platform): string {
  if (platform !== "win32") return path.posix.resolve(p);
  const unc = /^\\\\\?\\UNC\\(.+)$/i.exec(p);
  const drive = /^\\\\\?\\([A-Za-z]:\\.*)$/.exec(p);
  const plain = unc ? `\\\\${unc[1]}` : drive ? drive[1] : p;
  return path.win32.resolve(plain);
}

function extraExcludes(): Set<string> {
  return new Set(
    (process.env["SACE_EXCLUDE"] ?? "")
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean),
  );
}

function structuralDirectory(root: string, rel: string): boolean {
  const name = path.posix.basename(rel);
  const absolute = path.join(root, rel);
  const exists = (file: string): boolean => fs.existsSync(path.join(absolute, file));
  if (PACKAGE_DIRS.has(name) || (rel === ".yarn/cache" || rel.endsWith("/.yarn/cache")) || exists("pyvenv.cfg")) return true;
  if (name === "vendor" && (exists("composer/installed.json") || exists("modules.txt"))) return true;
  if (name === ".lake" && (exists("packages") || fs.existsSync(path.join(absolute, "../lake-manifest.json")))) return true;
  if (name === ".build" && (exists("checkouts") || fs.existsSync(path.join(absolute, "../Package.resolved")))) return true;
  try {
    const tag = path.join(absolute, "CACHEDIR.TAG");
    if (!fs.lstatSync(tag).isFile()) return false;
    const fd = fs.openSync(tag, "r");
    try {
      const first = Buffer.alloc(64);
      const read = fs.readSync(fd, first, 0, first.length, 0);
      return first.subarray(0, read).toString().split(/\r?\n/, 1)[0] === "Signature: 8a477f597d28d172789f06886806bc55";
    } finally {
      fs.closeSync(fd);
    }
  } catch {
    return false;
  }
}

/** Existing regular, non-symlink source paths from an authoritative path manifest. */
export function selectSourceFiles(root: string, paths: string[], accept: (rel: string) => boolean): string[] {
  const realRoot = fs.realpathSync(root);
  const results = new Set<string>();
  for (const rel of paths) {
    if (!accept(rel) || rel.includes("\\") || rel.includes(":")) continue;
    if (rel.split("/").some((part) => part === "" || part === "." || part === ".." || VCS_METADATA.has(part.toLowerCase()))) continue;
    const absolute = path.join(root, rel);
    try {
      if (fs.lstatSync(absolute).isFile() && fs.realpathSync(absolute) === path.join(realRoot, rel)) results.add(absolute);
    } catch {
      // Git's cached list can include working-tree deletions.
    }
  }
  return [...results].sort();
}

/** `SACE_RESPECT_GITIGNORE` (default ON; `0` / `false` / `no` / `off` disable it). */
export function respectGitignore(): boolean {
  const v = (process.env["SACE_RESPECT_GITIGNORE"] ?? "").trim().toLowerCase();
  return !(v === "0" || v === "false" || v === "no" || v === "off");
}

/**
 * Repo-relative paths of every tracked or untracked-but-not-ignored file under `root`
 * (`git ls-files --cached --others --exclude-standard`), or `null` when `root` is not inside a git
 * worktree, Git is unavailable, or Git ignore support is disabled.
 */
export function gitListFiles(root: string): string[] | null {
  if (!respectGitignore()) return null;
  let out: string;
  try {
    out = execFileSync("git", ["-C", root, "ls-files", "-z", "--cached", "--others", "--exclude-standard"], {
      encoding: "utf8",
      maxBuffer: 1024 * 1024 * 1024,
      stdio: ["ignore", "pipe", "ignore"],
    });
  } catch {
    return null;
  }
  const seen = new Set<string>();
  for (const rel of out.split("\0")) {
    if (rel) seen.add(rel);
  }
  return Array.from(seen);
}

/** Standalone adapter discovery. SACE supplies its canonical file manifest when managing the adapter. */
export function collectSourceFiles(rootDir: string, accept: (relPosix: string) => boolean): string[] {
  const extra = extraExcludes();
  const selected = (rel: string): boolean => accept(rel) && !rel.split("/").some((part) => extra.has(part));
  const listed = gitListFiles(rootDir);
  if (listed) return selectSourceFiles(rootDir, listed, selected);

  const results: string[] = [];
  const walk = (dir: string): void => {
    let entries: fs.Dirent[];
    try {
      entries = fs.readdirSync(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      if (VCS_METADATA.has(entry.name.toLowerCase()) || extra.has(entry.name)) continue;
      const full = path.join(dir, entry.name);
      const rel = toPosix(path.relative(rootDir, full));
      if (entry.isDirectory()) {
        if (!structuralDirectory(rootDir, rel)) walk(full);
      } else if (entry.isFile() && selected(rel)) {
        results.push(full);
      }
    }
  };
  walk(rootDir);
  return results.sort();
}

// ── Config file watching ────────────────────────────────────────────────────────────────────

/** `mtimeMs` + `size` of a watched config file, or `null` while it does not exist. */
export type FileStamp = { mtimeMs: number; size: number } | null;

export function statStamp(absPath: string): FileStamp {
  try {
    const st = fs.statSync(absPath);
    return st.isFile() ? { mtimeMs: st.mtimeMs, size: st.size } : null;
  } catch {
    return null;
  }
}

/**
 * The config files (`tsconfig` chains, `package.json`s, lockfiles) a cached value was derived from,
 * each with the stamp it had when it was read. Absent files are watched too, so creating one counts.
 */
export class ConfigWatch {
  private readonly stamps = new Map<string, FileStamp>();

  /** Record `absPath` (call BEFORE reading it: a write racing the read then shows up as a change). */
  track(absPath: string): void {
    const abs = path.resolve(absPath);
    if (!this.stamps.has(abs)) this.stamps.set(abs, statStamp(abs));
  }

  /** One `stat` per watched file and no reads: was any of them created, deleted or rewritten? */
  changed(): boolean {
    for (const [abs, old] of this.stamps) {
      const now = statStamp(abs);
      if (now === null || old === null ? now !== old : now.mtimeMs !== old.mtimeMs || now.size !== old.size) return true;
    }
    return false;
  }

  files(): string[] {
    return Array.from(this.stamps.keys()).sort();
  }
}

/** Root-level files that change what workspace packages resolve to (installs, workspace globs). */
const ROOT_MANIFESTS = ["package.json", "package-lock.json", "pnpm-lock.yaml", "pnpm-workspace.yaml", "yarn.lock"];

// ── tsconfig ────────────────────────────────────────────────────────────────────────────────

const MAX_EXTENDS_DEPTH = 8;

export interface TsconfigChain {
  options: Record<string, unknown>;
  /** Absolute directory `paths` targets are relative to (`baseUrl` if set, else the defining config's dir). */
  pathsBase: string | null;
  baseUrlAbs: string | null;
  /** Project references belong to this config alone. */
  references?: string[];
}

function resolveExtends(fromDir: string, ext: string, watch?: ConfigWatch): string | null {
  const tryFile = (p: string): string | null => {
    watch?.track(p);
    try {
      return fs.statSync(p).isFile() ? p : null;
    } catch {
      return null;
    }
  };
  if (ext.startsWith(".") || path.isAbsolute(ext)) {
    const base = path.resolve(fromDir, ext);
    return tryFile(base) ?? tryFile(`${base}.json`) ?? tryFile(path.join(base, "tsconfig.json"));
  }
  // Package extends (`@tsconfig/node20/tsconfig.json`, `@acme/tsconfig`): search node_modules upward.
  let cur = fromDir;
  for (let i = 0; i < 32; i++) {
    const base = path.join(cur, "node_modules", ext);
    const hit = tryFile(base) ?? tryFile(`${base}.json`) ?? tryFile(path.join(base, "tsconfig.json"));
    if (hit) return hit;
    const parent = path.dirname(cur);
    if (parent === cur) break;
    cur = parent;
  }
  return null;
}

/**
 * Merge a tsconfig `extends` chain (depth-capped, cycle-safe). `ts.readConfigFile` is the real TS JSON
 * parser: it tolerates `//` and `/* *\/` comments and trailing commas without mangling strings such as
 * `"@command/*"` or `"libs/*\/src/index.ts"`.
 */
export function readTsconfigChain(
  configPath: string,
  depth: number = 0,
  visited: Set<string> = new Set<string>(),
  watch?: ConfigWatch,
): TsconfigChain {
  const empty: TsconfigChain = { options: {}, pathsBase: null, baseUrlAbs: null };
  const abs = path.resolve(configPath);
  if (depth > MAX_EXTENDS_DEPTH || visited.has(abs)) return empty;
  watch?.track(abs);
  if (!fs.existsSync(abs)) return empty;
  const parsed = ts.readConfigFile(abs, ts.sys.readFile);
  if (parsed.error || !parsed.config || typeof parsed.config !== "object") return empty;
  const cfg = parsed.config as {
    extends?: unknown;
    compilerOptions?: Record<string, unknown>;
    references?: unknown;
  };
  visited.add(abs);
  const dir = path.dirname(abs);

  let merged: TsconfigChain = { options: {}, pathsBase: null, baseUrlAbs: null };
  const extList = Array.isArray(cfg.extends)
    ? cfg.extends.filter((e): e is string => typeof e === "string")
    : typeof cfg.extends === "string"
      ? [cfg.extends]
      : [];
  for (const ext of extList) {
    const target = resolveExtends(dir, ext, watch);
    if (!target) continue;
    const parent = readTsconfigChain(target, depth + 1, visited, watch);
    merged = {
      options: { ...merged.options, ...parent.options },
      pathsBase: parent.pathsBase ?? merged.pathsBase,
      baseUrlAbs: parent.baseUrlAbs ?? merged.baseUrlAbs,
    };
  }
  const own = cfg.compilerOptions ?? {};
  merged.options = { ...merged.options, ...own };
  if (typeof own["baseUrl"] === "string") merged.baseUrlAbs = path.resolve(dir, own["baseUrl"]);
  if (own["paths"] && typeof own["paths"] === "object") merged.pathsBase = dir;
  // `rootDirs` entries are relative to the config that sets them: keep them absolute.
  if (Array.isArray(own["rootDirs"])) {
    merged.options["rootDirs"] = own["rootDirs"].filter((r): r is string => typeof r === "string").map((r) => path.resolve(dir, r));
  }
  if (Array.isArray(cfg.references)) {
    merged.references = cfg.references.flatMap((reference) => {
      if (typeof reference?.path !== "string") return [];
      const target = path.resolve(dir, reference.path);
      return [target.endsWith(".json") ? target : path.join(target, "tsconfig.json")];
    });
  }
  visited.delete(abs);
  return merged;
}

// ── Workspace configuration ─────────────────────────────────────────────────────────────────

export interface PathsEntry {
  pattern: string;
  prefix: string;
  suffix: string;
  hasWildcard: boolean;
  /** Repo-relative POSIX targets (may contain one `*`). */
  targets: string[];
}

export interface WorkspacePackage {
  name: string;
  /** Repo-relative POSIX directory ("" for the repo root). */
  dirRel: string;
  /** Subpath (`.`, `./foo`, `./*`) -> candidate targets relative to `dirRel`. */
  exports: Map<string, string[]>;
  /** `types` / `typings` / `module` / `main` targets relative to `dirRel`. */
  entryFields: string[];
}

/**
 * Relative specifier style: `.js` (NodeNext), extensionless (bundlers), or `ts` (the target's own
 * `.ts` / `.tsx` / `.mts` / `.cts` source extension: Node type stripping, `allowImportingTsExtensions`).
 */
export type ImportExtStyle = "js" | "none" | "ts";

export interface WorkspaceConfig extends SourceResolution {
  absRoot: string;
  hasTsconfig: boolean;
  /** Workspace config and per-file discovery mode. */
  searchPackageTsconfigs: boolean;
  sourceTsconfigs: Map<string, SourceTsconfig>;
  packages: Map<string, WorkspacePackage>;
  /** Directories (repo-relative) already probed for a `package.json`. */
  probedPackageDirs: Set<string>;
  /** Cached repo-wide import extension style (computed lazily). */
  extStyle: ImportExtStyle | null;
  /** `compilerOptions.allowJs` / `checkJs` of the nearest tsconfig chain that sets them (or null). */
  allowJs: boolean | null;
  checkJs: boolean | null;
  /** Effective `noImplicitAny` (`noImplicitAny`, else `strict`) of the nearest chain setting either (or null). */
  noImplicitAny: boolean | null;
  /** Every config file this was derived from (see `refreshWorkspaceConfigIfChanged`). */
  watch: ConfigWatch;
}

const workspaceConfigCache = new Map<string, WorkspaceConfig>();

/**
 * The workspace the repo's `sace.toml` names for this sidecar (`[[adapters]] root` / `project`,
 * #142), handed over by the server as the absolute `SACE_ADAPTER_ROOT` / `SACE_ADAPTER_PROJECT`;
 * `null` fields when unset (walk-up discovery).
 */
export function configuredAdapterLayout(): { root: string | null; project: string | null } {
  const abs = (key: string): string | null => {
    const v = (process.env[key] ?? "").trim();
    return v ? realRoot(v) : null;
  };
  return { root: abs("SACE_ADAPTER_ROOT"), project: abs("SACE_ADAPTER_PROJECT") };
}

/**
 * Candidate tsconfig files: the configured project alone when it exists, else the configured root's
 * (or `absRoot`'s) own, then each ancestor's, up to the git root / $HOME.
 */
function tsconfigCandidates(absRoot: string, watch?: ConfigWatch): string[] {
  const { root, project } = configuredAdapterLayout();
  if (project) {
    watch?.track(project);
    if (fs.existsSync(project)) return [project];
  }
  const out: string[] = [];
  let home = "";
  try {
    home = fs.realpathSync(os.homedir());
  } catch {
    home = os.homedir();
  }
  let cur = root ?? (project ? path.dirname(project) : absRoot);
  for (let depth = 0; depth < 12; depth++) {
    for (const name of ["tsconfig.json", "tsconfig.base.json"]) {
      const p = path.join(cur, name);
      watch?.track(p);
      if (fs.existsSync(p)) out.push(p);
    }
    if (fs.existsSync(path.join(cur, ".git"))) break;
    const parent = path.dirname(cur);
    if (parent === cur || parent === home || cur === home) break;
    cur = parent;
  }
  return out;
}

function realRoot(repoRoot: string): string {
  const abs = path.resolve(repoRoot);
  try {
    return fs.realpathSync(abs);
  } catch {
    return abs;
  }
}

/** Load (and cache per root) the workspace's tsconfig aliases and module resolution. */
export function getWorkspaceConfig(repoRoot: string): WorkspaceConfig {
  const absRoot = path.resolve(repoRoot);
  const cached = workspaceConfigCache.get(absRoot);
  if (cached) return cached;
  const realAbs = realRoot(absRoot);

  const watch = new ConfigWatch();
  for (const name of ROOT_MANIFESTS) watch.track(path.join(realAbs, name));
  const candidates = tsconfigCandidates(realAbs, watch);
  let moduleResolution: string | null = null;
  let module: string | null = null;
  let baseUrlAbs: string | null = null;
  let pathsChain: TsconfigChain | null = null;
  let allowJs: boolean | null = null;
  let checkJs: boolean | null = null;
  let noImplicitAny: boolean | null = null;
  let rootDirs: string[] | undefined;
  for (const c of candidates) {
    const chain = readTsconfigChain(c, 0, new Set<string>(), watch);
    baseUrlAbs ??= chain.baseUrlAbs;
    if (allowJs === null && typeof chain.options["allowJs"] === "boolean") allowJs = chain.options["allowJs"] as boolean;
    if (checkJs === null && typeof chain.options["checkJs"] === "boolean") checkJs = chain.options["checkJs"] as boolean;
    if (noImplicitAny === null) {
      const v = chain.options["noImplicitAny"] ?? chain.options["strict"];
      if (typeof v === "boolean") noImplicitAny = v;
    }
    if (rootDirs === undefined && Array.isArray(chain.options["rootDirs"])) {
      rootDirs = (chain.options["rootDirs"] as string[]).map((r) => toPosix(path.relative(realAbs, r)));
    }
    if (moduleResolution === null && typeof chain.options["moduleResolution"] === "string") {
      moduleResolution = (chain.options["moduleResolution"] as string).toLowerCase();
    }
    if (module === null && typeof chain.options["module"] === "string") {
      module = (chain.options["module"] as string).toLowerCase();
    }
    if (!pathsChain && chain.options["paths"] && typeof chain.options["paths"] === "object") {
      pathsChain = chain;
    }
  }
  if (moduleResolution === null && (module === "nodenext" || module === "node16" || module === "node18")) {
    moduleResolution = module;
  }

  const layout = configuredAdapterLayout();
  const cfg: WorkspaceConfig = {
    absRoot: realAbs,
    hasTsconfig: candidates.length > 0,
    moduleResolution,
    ...tsconfigPaths(realAbs, pathsChain),
    baseUrlRel: baseUrlAbs === null ? null : toPosix(path.relative(realAbs, baseUrlAbs)),
    configPath: candidates[0] ?? null,
    searchPackageTsconfigs: layout.root === null && layout.project === null,
    sourceTsconfigs: new Map(),
    packages: new Map(),
    probedPackageDirs: new Set(),
    extStyle: null,
    allowJs,
    checkJs,
    noImplicitAny,
    watch,
    ...(rootDirs ? { rootDirs } : {}),
  };
  workspaceConfigCache.set(absRoot, cfg);
  return cfg;
}

/**
 * Rebuild the cached configuration of `repoRoot` if one of its tsconfig / package.json / lockfile
 * inputs changed on disk since it was read, so new `paths` aliases or workspace `exports` apply on
 * the next call without restarting the sidecar. Unchanged: one `stat` per watched file, no reads.
 * Returns whether it was rebuilt (callers then drop what they derived from it).
 */
export function refreshWorkspaceConfigIfChanged(repoRoot: string): boolean {
  const absRoot = path.resolve(repoRoot);
  const cached = workspaceConfigCache.get(absRoot);
  if (!cached || !cached.watch.changed()) return false;
  workspaceConfigCache.delete(absRoot);
  const fresh = getWorkspaceConfig(absRoot);
  // The import extension style is a property of the sources (seeded from the file list at import):
  // keep it unless the resolution mode that can force it changed.
  if (fresh.moduleResolution === cached.moduleResolution) fresh.extStyle = cached.extStyle;
  return true;
}

/** Forget cached workspace configuration (a fresh `import_repo` re-reads tsconfig / package.json). */
export function resetWorkspaceConfig(repoRoot: string): void {
  workspaceConfigCache.delete(path.resolve(repoRoot));
}

/** `exports` value -> ordered candidate targets (types first, then ESM, then CJS). */
function exportConditionTargets(v: unknown, depth = 0): string[] {
  if (depth > 6) return [];
  if (typeof v === "string") return [v];
  if (Array.isArray(v)) return v.flatMap((x) => exportConditionTargets(x, depth + 1));
  if (!v || typeof v !== "object") return [];
  const obj = v as Record<string, unknown>;
  const order = ["types", "typings", "source", "development", "import", "module", "node", "default", "require"];
  const out: string[] = [];
  for (const k of order) {
    if (k in obj) out.push(...exportConditionTargets(obj[k], depth + 1));
  }
  for (const [k, val] of Object.entries(obj)) {
    if (!order.includes(k)) out.push(...exportConditionTargets(val, depth + 1));
  }
  return out;
}

function parsePackageJson(absFile: string, dirRel: string): WorkspacePackage | null {
  let text: string;
  try {
    text = fs.readFileSync(absFile, "utf8");
  } catch {
    return null;
  }
  let pkg: Record<string, unknown>;
  try {
    pkg = JSON.parse(text) as Record<string, unknown>;
  } catch {
    const loose = ts.parseConfigFileTextToJson(absFile, text);
    if (loose.error || !loose.config) return null;
    pkg = loose.config as Record<string, unknown>;
  }
  if (typeof pkg["name"] !== "string" || !pkg["name"]) return null;
  const exportsMap = new Map<string, string[]>();
  const exp = pkg["exports"];
  if (typeof exp === "string" || Array.isArray(exp)) {
    exportsMap.set(".", exportConditionTargets(exp));
  } else if (exp && typeof exp === "object") {
    const keys = Object.keys(exp as Record<string, unknown>);
    if (keys.some((k) => k.startsWith("."))) {
      for (const k of keys) {
        if (k.startsWith(".")) exportsMap.set(k, exportConditionTargets((exp as Record<string, unknown>)[k]));
      }
    } else {
      exportsMap.set(".", exportConditionTargets(exp));
    }
  }
  const entryFields: string[] = [];
  for (const f of ["types", "typings", "source", "module", "main"]) {
    if (typeof pkg[f] === "string") entryFields.push(pkg[f] as string);
  }
  return { name: pkg["name"] as string, dirRel, exports: exportsMap, entryFields };
}

/**
 * Register every workspace `package.json` found in the directories (and ancestors up to the root) of
 * `relFiles`. Each directory is probed once per process, so repeated calls are O(new directories).
 */
export function discoverWorkspacePackages(cfg: WorkspaceConfig, relFiles: Iterable<string>): void {
  for (const rel of relFiles) {
    let dir = path.posix.dirname(rel);
    for (let i = 0; i < 64; i++) {
      const key = dir === "." ? "" : dir;
      if (key.startsWith("..")) break;
      if (cfg.probedPackageDirs.has(key)) break;
      cfg.probedPackageDirs.add(key);
      const pj = path.join(cfg.absRoot, key, "package.json");
      if (fs.existsSync(pj)) {
        cfg.watch.track(pj);
        const pkg = parsePackageJson(pj, key);
        // First (shallowest-sorted) wins on duplicate names; keeps resolution deterministic.
        if (pkg && (!cfg.packages.has(pkg.name) || cfg.packages.get(pkg.name)!.dirRel > key)) {
          cfg.packages.set(pkg.name, pkg);
        }
      }
      if (key === "") break;
      dir = path.posix.dirname(key);
    }
  }
}

// ── Import extension style ──────────────────────────────────────────────────────────────────

const JS_EXT_SPEC_RE = /\.(?:[cm]?js|jsx)$/;

const RELATIVE_SPEC_RE = /(?:from\s+|import\s*\(\s*|import\s+|export\s+\*\s+from\s+)["'](\.{1,2}\/[^"']*)["']/g;

/**
 * Count relative module specifiers in source text: with a `.js`-style extension, with an explicit
 * TypeScript source extension (`./assets.ts`; never `.d.ts`), and extensionless.
 */
export function countSpecifierStyles(text: string): { js: number; none: number; ts: number } {
  let js = 0;
  let none = 0;
  let tsExt = 0;
  RELATIVE_SPEC_RE.lastIndex = 0;
  for (let m = RELATIVE_SPEC_RE.exec(text); m; m = RELATIVE_SPEC_RE.exec(text)) {
    const spec = m[1]!;
    if (JS_EXT_SPEC_RE.test(spec)) js++;
    else if (/\.[cm]?tsx?$/.test(spec) && !/\.d\.[cm]?ts$/.test(spec)) tsExt++;
    else if (!/\.(?:json|css|scss|svg|png|ts|tsx|mts|cts)$/.test(spec)) none++;
  }
  return { js, none, ts: tsExt };
}

function styleFromResolution(cfg: WorkspaceConfig): ImportExtStyle {
  const mr = cfg.moduleResolution;
  if (mr === "nodenext" || mr === "node16" || mr === "node18") return "js";
  if (mr === "bundler" || mr === "node" || mr === "node10" || mr === "classic") return "none";
  return "js";
}

/**
 * Repo-wide import extension style: `nodenext` / `node16` always need `.js`; otherwise the majority
 * style of relative specifiers in (up to) the first 200 sorted source files decides; with no evidence
 * the tsconfig resolution decides (`bundler` / `node` -> extensionless), and with no tsconfig `.js`.
 */
export function repoImportExtStyle(cfg: WorkspaceConfig, absFiles?: string[]): ImportExtStyle {
  if (cfg.extStyle) return cfg.extStyle;
  const byResolution = styleFromResolution(cfg);
  const mr = cfg.moduleResolution;
  if (mr === "nodenext" || mr === "node16" || mr === "node18") {
    cfg.extStyle = "js";
    return "js";
  }
  const files = absFiles ?? collectSourceFiles(cfg.absRoot, isSourcePath);
  let js = 0;
  let none = 0;
  for (const f of files.slice(0, 200)) {
    try {
      const c = countSpecifierStyles(fs.readFileSync(f, "utf8"));
      js += c.js;
      none += c.none;
    } catch {
      // unreadable
    }
  }
  cfg.extStyle = js === none ? byResolution : js > none ? "js" : "none";
  return cfg.extStyle;
}

/**
 * Style evidenced by one container's own stored (verbatim) import lines, if any. Explicit `.ts`
 * specifiers are always stored verbatim, so a file written for Node type stripping keeps deriving
 * `./x.ts` imports even in a repository whose majority style is `.js`.
 */
export function containerImportExtStyle(importLines: string[]): ImportExtStyle | null {
  let js = 0;
  let none = 0;
  let tsExt = 0;
  for (const line of importLines) {
    const c = countSpecifierStyles(line);
    js += c.js;
    none += c.none;
    tsExt += c.ts;
  }
  if (tsExt > js && tsExt > none) return "ts";
  if (js === none) return null;
  return js > none ? "js" : "none";
}

/** Whether `module` / `moduleResolution` must be `NodeNext` (else `Bundler`, which accepts extensionless). */
export function usesNodeNextResolution(cfg: WorkspaceConfig | null): boolean {
  if (!cfg) return true;
  const mr = cfg.moduleResolution;
  if (mr === "nodenext" || mr === "node16" || mr === "node18") return true;
  if (mr) return false;
  return repoImportExtStyle(cfg) === "js";
}

// ── Module resolver ─────────────────────────────────────────────────────────────────────────

export type ResolveResult =
  /** Resolved to a source file in the file set (`queryTransform`: bundler `?raw`/`?worker`/`?url` synthetic exports). */
  | { kind: "file"; rel: string; queryTransform?: true }
  /** Relative / alias / workspace specifier that matches nothing in the file set. */
  | { kind: "unresolved" }
  /** npm package, `node:` builtin, or anything else outside the repository. */
  | { kind: "external" };

export function isRelativeSpecifier(spec: string): boolean {
  return spec === "." || spec === ".." || spec.startsWith("./") || spec.startsWith("../");
}

/**
 * Strip a bundler query or fragment suffix (`./foo.css?inline`, `./worker.ts?worker`,
 * `./sprite.svg#icon`) while leaving Node `#subpath` imports (leading `#`) untouched.
 */
function stripQueryOrHash(spec: string): string | null {
  const idx = spec.search(/[?#]/);
  return idx > 0 ? spec.slice(0, idx) : null;
}

/**
 * The one module resolver: relative specifiers, tsconfig `paths` (exact first, then longest
 * wildcard prefix — like TypeScript) and workspace packages (`exports` / `types` / `main`, with
 * `dist/` -> `src/` and `.js` -> `.ts` source mapping). Answers are over repo-relative paths in
 * `files`; non-relative answers are memoized per project and specifier.
 */
export class ModuleResolver {
  private readonly tsconfigByDir = new Map<string, string | null>();
  private readonly projectFiles = new Map<string, Set<string>>();
  private readonly bareCache = new Map<string | null, Map<string, ResolveResult>>();
  private readonly externalSpecCache = new Map<string, ReadonlySet<string> | null>();
  private readonly externalFileCache = new Map<string, { names: Set<string>; open: boolean }>();

  /**
   * @param probeRoot absolute repository root used to recognise relative imports of NON-TypeScript
   *   files that exist on disk (`./legacy.js`, `./data.json`, `./types.d.ts`, `./logo.svg`): those are
   *   external to the snapshot, not unresolved.
   */
  constructor(
    readonly files: ReadonlySet<string>,
    readonly cfg: WorkspaceConfig | null,
    readonly probeRoot: string | null = null,
  ) {}

  private sourceResolution(fromRel: string): SourceResolution | null {
    const workspace = this.cfg;
    if (!workspace) return null;
    if (!workspace.searchPackageTsconfigs) return workspace;
    const configPath = this.nearestTsconfig(path.posix.dirname(fromRel));
    if (!configPath) return workspace;
    const project = loadSourceTsconfig(workspace, configPath);
    if (project.references.length > 0) {
      const sourcePath = toPosix(path.resolve(workspace.absRoot, fromRel));
      if (!this.projectIncludes(configPath, sourcePath)) {
        const referenced = this.referencedResolution(configPath, sourcePath, new Set<string>());
        if (referenced) return referenced;
      }
    }
    return configPath === workspace.configPath ? workspace : project.resolution;
  }

  private nearestTsconfig(dir: string): string | null {
    const workspace = this.cfg;
    if (!workspace) return null;
    if (dir === "." || dir === ".." || dir.startsWith("../") || path.posix.isAbsolute(dir)) {
      return workspace.configPath;
    }
    const cached = this.tsconfigByDir.get(dir);
    if (cached !== undefined) return cached;
    const configPath = path.join(workspace.absRoot, dir, "tsconfig.json");
    workspace.watch.track(configPath);
    const nearest = ts.sys.fileExists(configPath) ? configPath : this.nearestTsconfig(path.posix.dirname(dir));
    this.tsconfigByDir.set(dir, nearest);
    return nearest;
  }

  /**
   * Solution configs can use named projects such as tsconfig.app.json and tsconfig.node.json
   * in the same directory. Use TypeScript's file matching to select the project that owns the file.
   */
  private referencedResolution(
    configPath: string,
    sourcePath: string,
    visited: Set<string>,
    depth = 0,
  ): SourceResolution | null {
    const workspace = this.cfg;
    if (!workspace || visited.has(configPath) || depth > 32) return null;
    visited.add(configPath);
    const project = loadSourceTsconfig(workspace, configPath);
    if (this.projectIncludes(configPath, sourcePath)) return project.resolution;
    for (const reference of project.references) {
      const relative = path.relative(path.dirname(reference), sourcePath);
      if (relative === ".." || relative.startsWith(`..${path.sep}`) || path.isAbsolute(relative)) continue;
      workspace.watch.track(reference);
      if (!ts.sys.fileExists(reference)) continue;
      const resolution = this.referencedResolution(reference, sourcePath, visited, depth + 1);
      if (resolution) return resolution;
    }
    return null;
  }

  private projectIncludes(configPath: string, sourcePath: string): boolean {
    let files = this.projectFiles.get(configPath);
    if (!files) {
      const parsed = ts.getParsedCommandLineOfConfigFile(configPath, {}, {
        ...ts.sys,
        onUnRecoverableConfigFileDiagnostic: () => {},
      });
      files = new Set(parsed?.fileNames.map((fileName) => toPosix(path.resolve(fileName))));
      this.projectFiles.set(configPath, files);
    }
    return files.has(sourcePath);
  }

  private existsOnDisk(baseRel: string): boolean {
    if (!this.probeRoot) return false;
    const abs = path.join(this.probeRoot, baseRel);
    const stripped = abs.replace(/\.(?:[cm]?jsx?|[cm]?tsx?)$/, "");
    for (const c of [
      abs,
      `${stripped}.js`,
      `${stripped}.jsx`,
      `${stripped}.mjs`,
      `${stripped}.cjs`,
      `${stripped}.d.ts`,
      `${stripped}.d.mts`,
      `${stripped}.d.cts`,
      `${stripped}.json`,
      path.join(abs, "index.js"),
      path.join(abs, "index.d.ts"),
    ]) {
      try {
        if (fs.statSync(c).isFile()) return true;
      } catch {
        // missing
      }
    }
    return false;
  }

  /**
   * tsconfig `rootDirs` (issue #78): a relative import that misses is looked up under the same
   * relative path in every other root dir. A hit in the snapshot is that file; a source that only
   * exists on disk (gitignored typegen output such as `.react-router/types/app/routes/+types/home.ts`)
   * is external. A React Router / Remix typegen import (a `+types/` path segment) whose generated
   * root dir does not exist yet (typegen not run) is external too; any other miss stays
   * `Unresolved`. `null` = the path is not covered by `rootDirs`.
   */
  private resolveViaRootDirs(fromRel: string, baseRel: string): ResolveResult | null {
    const roots = this.sourceResolution(fromRel)?.rootDirs ?? [];
    const within = (root: string): string | null =>
      root === "" ? baseRel : baseRel.startsWith(`${root}/`) ? baseRel.slice(root.length + 1) : null;
    const home = roots.filter((r) => within(r) !== null).sort((a, b) => b.length - a.length)[0];
    if (home === undefined) return null;
    const suffix = within(home)!;
    const probeRoot = this.probeRoot ?? this.cfg?.absRoot ?? null;
    let generated = false;
    for (const root of roots) {
      if (root === home || root.startsWith("..")) continue;
      const cand = path.posix.normalize(root === "" ? suffix : `${root}/${suffix}`);
      const hit = this.resolveBase(cand);
      if (hit) return { kind: "file", rel: hit };
      if (!probeRoot) continue;
      const stripped = path.join(probeRoot, cand).replace(/\.(?:[cm]?jsx?|[cm]?tsx?)$/, "");
      const onDisk = [".ts", ".tsx", ".mts", ".cts", ".d.ts"].some((ext) => {
        try {
          return fs.statSync(`${stripped}${ext}`).isFile();
        } catch {
          return false;
        }
      });
      if (onDisk || this.existsOnDisk(cand)) return { kind: "external" };
      if (/(?:^|\/)\+types\//.test(suffix) && !fs.existsSync(path.join(probeRoot, root))) generated = true;
    }
    return generated ? { kind: "external" } : null;
  }

  /** Resolve a repo-relative base path (with or without extension, or a directory) to a file. */
  resolveBase(baseRel: string): string | null {
    const files = this.files;
    const extMatch = /\.(?:[cm]?jsx?|[cm]?tsx?)$/.exec(baseRel);
    const stripped = extMatch ? baseRel.slice(0, -extMatch[0].length) : baseRel;
    const ext = extMatch?.[0] ?? "";
    const preferred: string[] = [];
    if (ext === ".mjs" || ext === ".mts") preferred.push(`${stripped}.mts`);
    if (ext === ".cjs" || ext === ".cts") preferred.push(`${stripped}.cts`);
    if (ext === ".tsx" || ext === ".jsx") preferred.push(`${stripped}.tsx`);
    const candidates = [
      ...preferred,
      `${stripped}.ts`,
      `${stripped}.tsx`,
      `${stripped}.mts`,
      `${stripped}.cts`,
      `${stripped}/index.ts`,
      `${stripped}/index.tsx`,
      `${stripped}/index.mts`,
      `${stripped}/index.cts`,
      baseRel,
      `${baseRel}/index.ts`,
      `${baseRel}/index.tsx`,
      // Plain JavaScript sources (TypeScript sources of the same base name win, like `tsc`).
      `${stripped}.js`,
      `${stripped}.jsx`,
      `${stripped}.mjs`,
      `${stripped}.cjs`,
      `${baseRel}/index.js`,
      `${baseRel}/index.jsx`,
      `${baseRel}/index.mjs`,
      `${baseRel}/index.cjs`,
    ];
    for (const c of candidates) {
      const n = path.posix.normalize(c);
      if (files.has(n)) return n;
    }
    return null;
  }

  resolve(fromRel: string, spec: string): ResolveResult {
    if (isRelativeSpecifier(spec)) {
      const base = path.posix.normalize(path.posix.join(path.posix.dirname(fromRel), spec));
      const hit = this.resolveBase(base);
      if (hit) return { kind: "file", rel: hit };
      if (this.existsOnDisk(base)) return { kind: "external" };
      const rootDirHit = this.resolveViaRootDirs(fromRel, base);
      if (rootDirHit) return rootDirHit;
      // Bundler query / fragment asset imports (`./preview.css?inline`, `./icon.svg?react`,
      // `./worker.ts?worker`): strip `?` / `#`. Internal source targets stay `{ kind: "file", queryTransform: true }`
      // so `dep_order` and impact edges are preserved; non-TS disk assets become `{ kind: "external" }`.
      const stripped = stripQueryOrHash(spec);
      if (stripped) {
        const cleanBase = path.posix.normalize(path.posix.join(path.posix.dirname(fromRel), stripped));
        const cleanHit = this.resolveBase(cleanBase);
        if (cleanHit) return { kind: "file", rel: cleanHit, queryTransform: true };
        if (this.existsOnDisk(cleanBase)) return { kind: "external" };
        const cleanRootDir = this.resolveViaRootDirs(fromRel, cleanBase);
        if (cleanRootDir) {
          return cleanRootDir.kind === "file"
            ? { kind: "file", rel: cleanRootDir.rel, queryTransform: true }
            : cleanRootDir;
        }
      }
      return { kind: "unresolved" };
    }
    if (spec.startsWith("node:") || spec.startsWith("/") || /^[a-z][a-z0-9+.-]*:/i.test(spec)) {
      return { kind: "external" };
    }
    const settings = this.sourceResolution(fromRel);
    if (!settings) return { kind: "external" };
    let cache = this.bareCache.get(settings.configPath);
    if (!cache) {
      cache = new Map();
      this.bareCache.set(settings.configPath, cache);
    }
    const cached = cache.get(spec);
    if (cached) return cached;
    const result = this.resolveBare(spec, settings);
    cache.set(spec, result);
    return result;
  }

  private resolveBare(spec: string, settings: SourceResolution): ResolveResult {
    const direct = this.resolveBareExact(spec, settings, false);
    if (direct.kind !== "unresolved") return direct;
    const stripped = stripQueryOrHash(spec);
    if (stripped) {
      const clean = this.resolveBareExact(stripped, settings, true);
      if (clean.kind === "file") return { kind: "file", rel: clean.rel, queryTransform: true };
      if (clean.kind === "external") return { kind: "external" };
    }
    return { kind: "unresolved" };
  }

  private resolveBareExact(spec: string, settings: SourceResolution, allowQueryAsset: boolean): ResolveResult {
    let matchedAlias = false;
    const exact = settings.pathsExact.get(spec);
    const tryTargets = (entry: PathsEntry, star: string): ResolveResult | null => {
      for (const t of entry.targets) {
        const targetRel = path.posix.normalize(t.replace("*", star));
        const hit = this.resolveBase(targetRel);
        if (hit) return { kind: "file", rel: hit };
        // Non-TS assets referenced via tsconfig `paths` (e.g. `@app/logo.svg`, `@app/styles.css?inline`).
        if ((allowQueryAsset || !isTsSourcePath(targetRel)) && this.existsOnDisk(targetRel)) {
          return { kind: "external" };
        }
      }
      return null;
    };
    if (exact) {
      matchedAlias = true;
      const hit = tryTargets(exact, "");
      if (hit) return hit;
    } else {
      for (const entry of settings.pathsWildcard) {
        if (spec.length < entry.prefix.length + entry.suffix.length) continue;
        if (!spec.startsWith(entry.prefix) || !spec.endsWith(entry.suffix)) continue;
        // A bare `*` catch-all (`"*": ["node_modules/*"]`) does not make every npm import "ours".
        if (entry.prefix !== "" || entry.suffix !== "") matchedAlias = true;
        const star = spec.slice(entry.prefix.length, spec.length - entry.suffix.length);
        const hit = tryTargets(entry, star);
        if (hit) return hit;
        break;
      }
    }

    if (settings.baseUrlRel !== null) {
      const target = path.posix.join(settings.baseUrlRel, spec);
      const hit = this.resolveBase(target);
      if (hit) return { kind: "file", rel: hit };
      if ((allowQueryAsset || !isTsSourcePath(target)) && this.existsOnDisk(target)) return { kind: "external" };
    }

    const segs = spec.split("/");
    const pkgName = spec.startsWith("@") ? segs.slice(0, 2).join("/") : segs[0]!;
    const pkg = this.cfg?.packages.get(pkgName);
    if (pkg) {
      const sub = spec.length > pkgName.length ? `.${spec.slice(pkgName.length)}` : ".";
      const hit = this.resolvePackageSubpath(pkg, sub);
      if (hit) return { kind: "file", rel: hit };
      if (this.resolvePackageDiskAsset(pkg, sub, allowQueryAsset)) return { kind: "external" };
      return { kind: "unresolved" };
    }
    return matchedAlias ? { kind: "unresolved" } : { kind: "external" };
  }

  private tsResolutionOptions(fromRel: string): ts.CompilerOptions {
    const mr = this.sourceResolution(fromRel)?.moduleResolution;
    const moduleResolution =
      mr === "nodenext"
        ? ts.ModuleResolutionKind.NodeNext
        : mr === "node16" || mr === "node18"
          ? ts.ModuleResolutionKind.Node16
          : ts.ModuleResolutionKind.Bundler;
    return {
      moduleResolution,
      module: moduleResolution === ts.ModuleResolutionKind.Bundler ? ts.ModuleKind.ESNext : ts.ModuleKind.NodeNext,
      resolvePackageJsonExports: true,
      resolvePackageJsonImports: true,
      allowJs: false,
    };
  }

  /**
   * Resolve exported names of an external package or on-disk declaration file (used for
   * `export * from "<pkg>"`) via TypeScript's own `ts.resolveModuleName`.
   *
   * Returns a closed `ReadonlySet<string>` when declaration files exist and are complete, or `null`
   * (open-world fallback) when `node_modules` is absent, the package is untyped JS, or a transitive
   * star re-export cannot be resolved on disk.
   */
  resolveExternalExports(fromRel: string, spec: string): ReadonlySet<string> | null {
    if (!this.probeRoot) return null;
    const dirRel = path.posix.dirname(fromRel);
    const cacheKey = `${dirRel}\0${spec}`;
    const cached = this.externalSpecCache.get(cacheKey);
    if (cached !== undefined) return cached;

    const opts = this.tsResolutionOptions(fromRel);
    const fromAbs = path.join(this.probeRoot, fromRel);
    const resolved = ts.resolveModuleName(spec, fromAbs, opts, ts.sys).resolvedModule;
    if (!resolved) {
      this.externalSpecCache.set(cacheKey, null);
      return null;
    }
    const collected = this.collectExternalFileExports(resolved.resolvedFileName, opts, new Set<string>(), 0);
    const out: ReadonlySet<string> | null = collected.open ? null : collected.names;
    this.externalSpecCache.set(cacheKey, out);
    return out;
  }

  private collectExternalFileExports(
    absFile: string,
    opts: ts.CompilerOptions,
    inProgress: Set<string>,
    depth: number,
  ): { names: Set<string>; open: boolean } {
    const abs = path.resolve(absFile);
    const cacheKey = `${opts.moduleResolution}\0${abs}`;
    const cached = this.externalFileCache.get(cacheKey);
    if (cached) return cached;
    if (depth > 16 || inProgress.has(abs)) return { names: new Set<string>(), open: false };
    if (!TS_SOURCE_RE.test(abs)) return { names: new Set<string>(), open: true };

    let text: string;
    try {
      text = fs.readFileSync(abs, "utf8");
    } catch {
      return { names: new Set<string>(), open: true };
    }

    inProgress.add(abs);
    const names = new Set<string>();
    const declared = new Set<string>();
    const namespaceExports = new Map<string, Set<string>>();
    let open = false;
    let hasAmbientModule = false;
    try {
      const scriptKind = abs.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
      const sf = ts.createSourceFile(abs, text, ts.ScriptTarget.Latest, false, scriptKind);
      const collectDecls = (stmts: readonly ts.Statement[], declSet: Set<string>, expSet: Set<string>): void => {
        for (const stmt of stmts) {
          const isExp = hasModifier(stmt, ts.SyntaxKind.ExportKeyword);
          const isDef = hasModifier(stmt, ts.SyntaxKind.DefaultKeyword);
          const record = (n: string | undefined): void => {
            if (!n) return;
            declSet.add(n);
            if (isExp) expSet.add(n);
          };
          if (ts.isTypeAliasDeclaration(stmt) || ts.isInterfaceDeclaration(stmt) || ts.isEnumDeclaration(stmt)) {
            record(stmt.name.text);
          } else if (ts.isClassDeclaration(stmt) || ts.isFunctionDeclaration(stmt)) {
            record(stmt.name?.text);
            if (isExp && isDef) expSet.add("default");
          } else if (ts.isVariableStatement(stmt)) {
            for (const d of stmt.declarationList.declarations) {
              const bound = new Set<string>();
              collectBindingNames(d.name, bound);
              for (const n of bound) record(n);
            }
          } else if (ts.isModuleDeclaration(stmt)) {
            if (ts.isIdentifier(stmt.name)) {
              record(stmt.name.text);
              if (stmt.body && ts.isModuleBlock(stmt.body)) {
                const nsNames = namespaceExports.get(stmt.name.text) ?? new Set<string>();
                collectDecls(stmt.body.statements, new Set<string>(), nsNames);
                namespaceExports.set(stmt.name.text, nsNames);
              }
            } else {
              hasAmbientModule = true;
            }
          }
        }
      };
      collectDecls(sf.statements, declared, names);

      for (const stmt of sf.statements) {
        if (ts.isExportAssignment(stmt)) {
          names.add("default");
          if (stmt.isExportEquals && ts.isIdentifier(stmt.expression)) {
            for (const n of namespaceExports.get(stmt.expression.text) ?? []) names.add(n);
          }
          continue;
        }
        if (!ts.isExportDeclaration(stmt)) continue;
        const clause = stmt.exportClause;
        if (stmt.moduleSpecifier && ts.isStringLiteral(stmt.moduleSpecifier)) {
          const subSpec = stmt.moduleSpecifier.text;
          if (!clause) {
            const subResolved = ts.resolveModuleName(subSpec, abs, opts, ts.sys).resolvedModule;
            if (!subResolved) {
              open = true;
            } else {
              const sub = this.collectExternalFileExports(subResolved.resolvedFileName, opts, inProgress, depth + 1);
              for (const n of sub.names) {
                if (n !== "default") names.add(n);
              }
              if (sub.open) open = true;
            }
          } else if (ts.isNamespaceExport(clause)) {
            names.add(clause.name.text);
          } else {
            for (const el of clause.elements) names.add(el.name.text);
          }
        } else if (clause && ts.isNamedExports(clause)) {
          for (const el of clause.elements) names.add(el.name.text);
        }
      }
      if (names.size === 0 && hasAmbientModule) open = true;
    } finally {
      inProgress.delete(abs);
    }

    const res = { names, open };
    // Only memoize complete (non-cyclic) results; root call has `inProgress.size === 0`.
    if (inProgress.size === 0) this.externalFileCache.set(cacheKey, res);
    return res;
  }

  private resolvePackageDiskAsset(pkg: WorkspacePackage, sub: string, allowQueryAsset: boolean): boolean {
    if (!this.probeRoot || sub === ".") return false;
    const check = (rel: string): boolean => {
      const targetRel = path.posix.normalize(path.posix.join(pkg.dirRel || ".", rel));
      return (allowQueryAsset || !isTsSourcePath(targetRel)) && this.existsOnDisk(targetRel);
    };
    const direct = pkg.exports.get(sub);
    if (direct?.some(check)) return true;
    for (const [key, targets] of pkg.exports) {
      const star = key.indexOf("*");
      if (star < 0) continue;
      const pre = key.slice(0, star);
      const post = key.slice(star + 1);
      if (!sub.startsWith(pre) || !sub.endsWith(post) || sub.length < pre.length + post.length) continue;
      const mid = sub.slice(pre.length, sub.length - post.length);
      if (targets.some((t) => check(t.replace("*", mid)))) return true;
    }
    const rest = sub.slice(2);
    return check(rest) || check(`src/${rest}`);
  }

  /** Map one package target (`./dist/index.js`) to a source file (`./src/index.ts`) in the file set. */
  private resolvePackageTarget(pkg: WorkspacePackage, target: string): string | null {
    const join = (t: string): string => path.posix.normalize(path.posix.join(pkg.dirRel || ".", t));
    const variants = new Set<string>([target]);
    const noDecl = target.replace(/\.d\.(?:ts|mts|cts)$/, ".ts");
    variants.add(noDecl);
    for (const v of Array.from(variants)) {
      for (const [from, to] of [
        ["dist/", "src/"],
        ["lib/", "src/"],
        ["build/", "src/"],
        ["out/", "src/"],
      ] as const) {
        if (v.includes(from)) variants.add(v.replace(from, to));
      }
    }
    for (const v of variants) {
      const hit = this.resolveBase(join(v));
      if (hit) return hit;
    }
    return null;
  }

  private resolvePackageSubpath(pkg: WorkspacePackage, sub: string): string | null {
    const direct = pkg.exports.get(sub);
    if (direct) {
      for (const t of direct) {
        const hit = this.resolvePackageTarget(pkg, t);
        if (hit) return hit;
      }
    }
    for (const [key, targets] of pkg.exports) {
      const star = key.indexOf("*");
      if (star < 0) continue;
      const pre = key.slice(0, star);
      const post = key.slice(star + 1);
      if (!sub.startsWith(pre) || !sub.endsWith(post) || sub.length < pre.length + post.length) continue;
      const mid = sub.slice(pre.length, sub.length - post.length);
      for (const t of targets) {
        const hit = this.resolvePackageTarget(pkg, t.replace("*", mid));
        if (hit) return hit;
      }
    }
    if (sub === ".") {
      for (const t of pkg.entryFields) {
        const hit = this.resolvePackageTarget(pkg, t);
        if (hit) return hit;
      }
      for (const t of ["src/index", "index", "lib/index"]) {
        const hit = this.resolveBase(path.posix.normalize(path.posix.join(pkg.dirRel || ".", t)));
        if (hit) return hit;
      }
      return null;
    }
    const rest = sub.slice(2);
    for (const t of [rest, `src/${rest}`]) {
      const hit = this.resolveBase(path.posix.normalize(path.posix.join(pkg.dirRel || ".", t)));
      if (hit) return hit;
    }
    return null;
  }
}

// ── Export graph (barrels) ──────────────────────────────────────────────────────────────────

export interface ExportTarget {
  id: string;
  ns: string;
}

/** One `export ... from` / `export { ... }` declaration of a module. */
export interface ReexportDecl {
  /** Module specifier (`""` for a local `export { a }`). */
  spec: string;
  /** The specifier names an npm package / builtin (never reported as unresolved). */
  external: boolean;
  /** Resolved target module (repo-relative), `null` when unresolved, `undefined` for local `export { a }`. */
  targetRel: string | null | undefined;
  /** `export * from` */
  star: boolean;
  /** `export * as ns from` */
  nsName: string | null;
  /** `export { imported as exported }` */
  names: Array<{ exported: string; imported: string }>;
  /** Bundler query transform on an internal source file (`./worker.ts?raw`). */
  queryTransform?: boolean;
}

/** How a module binds a local name through an import declaration. */
export interface ImportBinding {
  spec: string;
  /** Resolved target module (repo-relative) or `null` when unresolved; `undefined` = external package. */
  targetRel: string | null | undefined;
  /** Imported export name; `default`; or `*` for a namespace import. */
  imported: string;
  /** Bound by a CommonJS `require(...)` declaration (JavaScript only) rather than an `import`. */
  require?: boolean;
  /** Bundler query transform on an internal source file (`./worker.ts?raw`, `./worker.ts?worker`). */
  queryTransform?: boolean;
}

export interface ModuleExports {
  /** Exported local declarations by exported name (`default` for default-exported declarations). */
  local: Map<string, ExportTarget[]>;
  /** All top-level declarations by name (for local `export { a }`). */
  decls: Map<string, ExportTarget[]>;
  reexports: ReexportDecl[];
  imports: Map<string, ImportBinding>;
  /** CommonJS module whose `module.exports` is not a static object literal: any name may exist. */
  opaque?: boolean;
  /** Exported names declared only in a sibling `.d.ts` / `.d.mts` / `.d.cts` file beside a JS module. */
  ambientExports?: ReadonlySet<string>;
}

/**
 * Cycle-safe, memoized resolution of `(module, exportName)` to canonical declarations through any
 * number of barrel hops. Returns the targets, `[]` for a namespace / external / sibling-declaration
 * export, or `null` when the name cannot be resolved.
 */
export class ExportGraph {
  private readonly memo = new Map<string, ExportTarget[] | null>();
  private readonly inProgress = new Set<string>();

  constructor(
    private readonly lookup: (rel: string) => ModuleExports | undefined,
    private readonly externalExports?: (fromRel: string, spec: string) => ReadonlySet<string> | null,
  ) {}

  resolveExport(rel: string, name: string): ExportTarget[] | null {
    return this.resolve(rel, name).result;
  }

  private resolve(rel: string, name: string): { result: ExportTarget[] | null; cyclic: boolean } {
    const key = `${rel}\0${name}`;
    const memo = this.memo.get(key);
    if (memo !== undefined) return { result: memo, cyclic: false };
    if (this.inProgress.has(key)) return { result: null, cyclic: true };
    const mod = this.lookup(rel);
    if (!mod) return { result: null, cyclic: false };
    this.inProgress.add(key);
    let cyclic = false;
    let result: ExportTarget[] | null = null;
    let resolvedExternal = false;
    try {
      const local = mod.local.get(name);
      if (local) {
        if (local.length > 0) result = local;
        else resolvedExternal = true;
      }
      if (!result) {
        for (const re of mod.reexports) {
          if (re.nsName === name && (re.targetRel || re.external)) {
            resolvedExternal = true;
            continue;
          }
          const hit = re.names.find((n) => n.exported === name);
          if (!hit) continue;
          if (re.targetRel === undefined) {
            // `export { a as b }` of a local declaration or of an imported binding.
            const decl = mod.decls.get(hit.imported);
            if (decl) {
              result = decl;
              break;
            }
            const imp = mod.imports.get(hit.imported);
            if (imp) {
              if (imp.targetRel === undefined || imp.queryTransform) {
                // Re-export of an external package symbol, on-disk asset, or query-transformed module.
                resolvedExternal = true;
              } else if (imp.targetRel) {
                if (imp.imported === "*") {
                  resolvedExternal = true;
                } else {
                  const r = this.resolve(imp.targetRel, imp.imported);
                  cyclic ||= r.cyclic;
                  if (r.result) {
                    if (r.result.length > 0) {
                      result = r.result;
                      break;
                    }
                    resolvedExternal = true;
                  }
                }
              }
            }
          } else if (re.external || re.queryTransform) {
            // Named re-export from an external package, on-disk asset, or query-transformed module.
            resolvedExternal = true;
          } else if (re.targetRel) {
            const r = this.resolve(re.targetRel, hit.imported);
            cyclic ||= r.cyclic;
            if (r.result) {
              if (r.result.length > 0) {
                result = r.result;
                break;
              }
              resolvedExternal = true;
            }
          }
        }
      }
      if (!result && name !== "default") {
        let hasExternalStar = false;
        for (const re of mod.reexports) {
          if (!re.star || re.nsName !== null) continue;
          if (re.external) {
            const extNames = this.externalExports ? this.externalExports(rel, re.spec) : null;
            if (extNames === null || extNames.has(name)) hasExternalStar = true;
            continue;
          }
          if (!re.targetRel) continue;
          const r = this.resolve(re.targetRel, name);
          cyclic ||= r.cyclic;
          if (r.result) {
            if (r.result.length > 0) {
              result = r.result;
              break;
            }
            resolvedExternal = true;
          }
        }
        if (!result && hasExternalStar) resolvedExternal = true;
      }
      // External / namespace / sibling-declaration / opaque CJS resolution: known to exist, no local symbol_id.
      if (!result && (resolvedExternal || mod.opaque || mod.ambientExports?.has(name))) result = [];
    } finally {
      this.inProgress.delete(key);
    }
    // A miss caused by hitting an in-progress cycle is only valid for this traversal: never memoize it.
    // Likewise, a fallback `[]` reached while a cycle was in progress might have missed a local symbol
    // behind the cycle, so only memoize `[]` when no cycle was encountered.
    if ((result && (result.length > 0 || !cyclic)) || (!result && !cyclic)) this.memo.set(key, result);
    return { result, cyclic };
  }
}

// ── Sibling `.d.ts` / `.d.mts` / `.d.cts` declarations beside JS modules ────────────────────

export interface SiblingDeclExports {
  names: Set<string>;
  reexports: ReexportDecl[];
}

function collectBindingNames(name: ts.BindingName, out: Set<string>): void {
  if (ts.isIdentifier(name)) {
    out.add(name.text);
    return;
  }
  for (const el of name.elements) {
    if (ts.isOmittedExpression(el)) continue;
    collectBindingNames(el.name, out);
  }
}

function hasModifier(node: ts.Node, kind: ts.SyntaxKind): boolean {
  return Boolean(ts.canHaveModifiers(node) && ts.getModifiers(node)?.some((m) => m.kind === kind));
}

function siblingDeclCandidates(relPath: string): string[] {
  if (relPath.endsWith(".mjs")) return [`${relPath.slice(0, -4)}.d.mts`, `${relPath.slice(0, -4)}.d.ts`];
  if (relPath.endsWith(".cjs")) return [`${relPath.slice(0, -4)}.d.cts`, `${relPath.slice(0, -4)}.d.ts`];
  if (relPath.endsWith(".jsx")) return [`${relPath.slice(0, -4)}.d.ts`, `${relPath.slice(0, -4)}.d.tsx`];
  if (relPath.endsWith(".js")) return [`${relPath.slice(0, -3)}.d.ts`];
  return [];
}

/** Locate the sibling `.d.ts` / `.d.mts` / `.d.cts` file beside a JS source file on disk, if any. */
export function findSiblingDeclaration(
  probeRoot: string | null,
  relPath: string,
): { rel: string; abs: string } | null {
  if (!probeRoot || !isJsSourcePath(relPath)) return null;
  for (const cand of siblingDeclCandidates(relPath)) {
    const abs = path.join(probeRoot, cand);
    try {
      if (fs.statSync(abs).isFile()) return { rel: cand, abs };
    } catch {
      // missing
    }
  }
  return null;
}

/**
 * Exported names and re-exports declared in a sibling `.d.ts` / `.d.mts` / `.d.cts` file beside
 * a JavaScript module (`tree.js` + `tree.d.ts`, `script.mjs` + `script.d.mts`). Returns `null`
 * when `relPath` is not JavaScript, has no `probeRoot`, or has no sibling declaration file.
 */
export function siblingDeclarationExports(relPath: string, resolver: ModuleResolver): SiblingDeclExports | null {
  const hit = findSiblingDeclaration(resolver.probeRoot, relPath);
  if (!hit) return null;
  const { rel: siblingRel, abs: siblingAbs } = hit;
  let text: string;
  try {
    text = fs.readFileSync(siblingAbs, "utf8");
  } catch {
    return null;
  }
  const scriptKind = siblingRel.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
  const sf = ts.createSourceFile(siblingAbs, text, ts.ScriptTarget.Latest, true, scriptKind);

  const names = new Set<string>();
  const declared = new Set<string>();
  const namespaceExports = new Map<string, Set<string>>();
  const reexports: ReexportDecl[] = [];

  const collectDeclNames = (
    stmts: readonly ts.Statement[],
    targetDeclared: Set<string>,
    targetExported: Set<string>,
  ): void => {
    for (const stmt of stmts) {
      const isExp = hasModifier(stmt, ts.SyntaxKind.ExportKeyword);
      const isDef = hasModifier(stmt, ts.SyntaxKind.DefaultKeyword);
      const record = (n: string | undefined): void => {
        if (!n) return;
        targetDeclared.add(n);
        if (isExp) targetExported.add(n);
      };
      if (
        ts.isTypeAliasDeclaration(stmt) ||
        ts.isInterfaceDeclaration(stmt) ||
        ts.isEnumDeclaration(stmt)
      ) {
        record(stmt.name.text);
      } else if (ts.isClassDeclaration(stmt) || ts.isFunctionDeclaration(stmt)) {
        record(stmt.name?.text);
        if (isExp && isDef) targetExported.add("default");
      } else if (ts.isVariableStatement(stmt)) {
        for (const d of stmt.declarationList.declarations) {
          const bound = new Set<string>();
          collectBindingNames(d.name, bound);
          for (const n of bound) record(n);
        }
      } else if (ts.isModuleDeclaration(stmt) && ts.isIdentifier(stmt.name)) {
        record(stmt.name.text);
        if (stmt.body && ts.isModuleBlock(stmt.body)) {
          const nsNames = namespaceExports.get(stmt.name.text) ?? new Set<string>();
          const nsDecl = new Set<string>();
          collectDeclNames(stmt.body.statements, nsDecl, nsNames);
          namespaceExports.set(stmt.name.text, nsNames);
        }
      }
    }
  };

  collectDeclNames(sf.statements, declared, names);

  const declImports = importBindingsOf(sf, siblingRel, resolver);

  for (const stmt of sf.statements) {
    if (ts.isExportAssignment(stmt)) {
      names.add("default");
      // `export = Foo`: if `namespace Foo` is also declared, expose its exported types/values too.
      if (stmt.isExportEquals && ts.isIdentifier(stmt.expression)) {
        for (const n of namespaceExports.get(stmt.expression.text) ?? []) names.add(n);
      }
      continue;
    }
    if (!ts.isExportDeclaration(stmt)) continue;
    if (stmt.moduleSpecifier && ts.isStringLiteral(stmt.moduleSpecifier)) {
      reexports.push(...reexportsOf([stmt], siblingRel, resolver));
      continue;
    }
    if (stmt.exportClause && ts.isNamedExports(stmt.exportClause)) {
      for (const el of stmt.exportClause.elements) {
        const exported = el.name.text;
        const imported = (el.propertyName ?? el.name).text;
        if (declared.has(imported)) {
          names.add(exported);
          continue;
        }
        const imp = declImports.get(imported);
        if (!imp) continue;
        if (imp.targetRel === undefined || imp.imported === "*" || imp.queryTransform) {
          names.add(exported);
        } else if (imp.targetRel) {
          reexports.push({
            spec: imp.spec,
            external: false,
            targetRel: imp.targetRel,
            star: false,
            nsName: null,
            names: [{ exported, imported: imp.imported }],
          });
        }
      }
    }
  }

  if (names.size === 0 && reexports.length === 0) return null;
  return { names, reexports };
}

// ── Syntactic module facts ──────────────────────────────────────────────────────────────────

/** One local name a CommonJS `require` declaration binds. */
export interface RequireBinding {
  local: string;
  spec: string;
  /** `*` for the whole `module.exports` (`const m = require("x")`), else the property name. */
  imported: string;
}

/** `require("lit")` / `require("lit").prop` -> the specifier and the accessed property (or `null`). */
function requireCallOf(expr: ts.Expression | undefined): { spec: string; prop: string | null } | null {
  let prop: string | null = null;
  if (expr && ts.isPropertyAccessExpression(expr)) {
    prop = expr.name.text;
    expr = expr.expression;
  }
  if (
    !expr ||
    !ts.isCallExpression(expr) ||
    !ts.isIdentifier(expr.expression) ||
    expr.expression.text !== "require" ||
    expr.arguments.length !== 1
  ) {
    return null;
  }
  const arg = expr.arguments[0]!;
  if (!ts.isStringLiteral(arg) && !ts.isNoSubstitutionTemplateLiteral(arg)) return null;
  return { spec: arg.text, prop };
}

/**
 * The bindings of a top-level CommonJS import statement — a non-exported `const` / `let` / `var`
 * whose every declarator is `x = require("m")`, `x = require("m").p` or `{ a, b: c } = require("m")`
 * (flat object patterns only) — or `null` for any other statement.
 */
export function requireBindingsOf(stmt: ts.Statement): RequireBinding[] | null {
  if (!ts.isVariableStatement(stmt)) return null;
  if (ts.getModifiers(stmt)?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword)) return null;
  const out: RequireBinding[] = [];
  for (const d of stmt.declarationList.declarations) {
    const call = requireCallOf(d.initializer);
    if (!call) return null;
    if (ts.isIdentifier(d.name)) {
      out.push({ local: d.name.text, spec: call.spec, imported: call.prop ?? "*" });
    } else if (ts.isObjectBindingPattern(d.name) && call.prop === null) {
      for (const el of d.name.elements) {
        if (el.dotDotDotToken || !ts.isIdentifier(el.name)) return null;
        const prop = el.propertyName ?? el.name;
        if (!ts.isIdentifier(prop) && !ts.isStringLiteral(prop)) return null;
        out.push({ local: el.name.text, spec: call.spec, imported: prop.text });
      }
    } else {
      return null;
    }
  }
  return out.length > 0 ? out : null;
}

/** `import` declarations of a module as bindings (plus whether each spec resolved). */
export function importBindingsOf(
  sf: ts.SourceFile,
  fromRel: string,
  resolver: ModuleResolver,
  statements: readonly ts.Statement[] = sf.statements,
): Map<string, ImportBinding> {
  const out = new Map<string, ImportBinding>();
  const js = isJsSourcePath(fromRel);
  for (const stmt of statements) {
    if (js) {
      for (const b of requireBindingsOf(stmt) ?? []) {
        const r = resolver.resolve(fromRel, b.spec);
        const targetRel = r.kind === "file" ? r.rel : r.kind === "unresolved" ? null : undefined;
        out.set(b.local, { spec: b.spec, targetRel, imported: b.imported, require: true });
      }
    }
    if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier) || !stmt.importClause) continue;
    const spec = stmt.moduleSpecifier.text;
    const r = resolver.resolve(fromRel, spec);
    const targetRel = r.kind === "file" ? r.rel : r.kind === "unresolved" ? null : undefined;
    const qt = r.kind === "file" && r.queryTransform ? { queryTransform: true as const } : {};
    const clause = stmt.importClause;
    if (clause.name) out.set(clause.name.text, { spec, targetRel, imported: "default", ...qt });
    if (clause.namedBindings) {
      if (ts.isNamespaceImport(clause.namedBindings)) {
        out.set(clause.namedBindings.name.text, { spec, targetRel, imported: "*", ...qt });
      } else {
        for (const el of clause.namedBindings.elements) {
          out.set(el.name.text, { spec, targetRel, imported: (el.propertyName ?? el.name).text, ...qt });
        }
      }
    }
  }
  return out;
}

/** `export ... from` / `export { ... }` declarations of a module. */
export function reexportsOf(
  statements: readonly ts.Statement[],
  fromRel: string,
  resolver: ModuleResolver,
): ReexportDecl[] {
  const out: ReexportDecl[] = [];
  for (const stmt of statements) {
    if (!ts.isExportDeclaration(stmt)) continue;
    let targetRel: string | null | undefined;
    let spec = "";
    let external = false;
    let queryTransform = false;
    if (stmt.moduleSpecifier && ts.isStringLiteral(stmt.moduleSpecifier)) {
      spec = stmt.moduleSpecifier.text;
      const r = resolver.resolve(fromRel, spec);
      targetRel = r.kind === "file" ? r.rel : null;
      external = r.kind === "external";
      queryTransform = r.kind === "file" && Boolean(r.queryTransform);
    } else {
      targetRel = undefined;
    }
    const qt = queryTransform ? { queryTransform: true as const } : {};
    const clause = stmt.exportClause;
    if (!clause) {
      out.push({ spec, external, targetRel, star: true, nsName: null, names: [], ...qt });
    } else if (ts.isNamespaceExport(clause)) {
      out.push({ spec, external, targetRel, star: true, nsName: clause.name.text, names: [], ...qt });
    } else {
      out.push({
        spec,
        external,
        targetRel,
        star: false,
        nsName: null,
        names: clause.elements.map((el) => ({ exported: el.name.text, imported: (el.propertyName ?? el.name).text })),
        ...qt,
      });
    }
  }
  return out;
}

/** Edge key of an unresolved binding: `<specifier>#<imported name>`. */
export function unresolvedKey(b: ImportBinding): string {
  return `${b.spec}#${b.imported}`;
}

/**
 * Local names bound to relative / workspace imports that cannot be resolved (unknown module, or a
 * name the module — through any barrel — does not export), mapped to their `Unresolved` edge target.
 * External packages never appear here.
 */
export function unresolvedBindings(
  imports: Map<string, ImportBinding>,
  graph: ExportGraph,
  localDeclNames: ReadonlySet<string>,
): Map<string, string> {
  const out = new Map<string, string>();
  for (const [local, b] of imports) {
    if (localDeclNames.has(local) || b.targetRel === undefined) continue;
    if (b.targetRel === null) {
      out.set(local, unresolvedKey(b));
      continue;
    }
    if (b.imported === "*" || b.queryTransform) continue;
    if (graph.resolveExport(b.targetRel, b.imported) === null) out.set(local, unresolvedKey(b));
  }
  return out;
}

interface SourceResolution {
  configPath: string | null;
  moduleResolution: string | null;
  pathsExact: Map<string, PathsEntry>;
  /** Wildcard patterns, longest prefix first. */
  pathsWildcard: PathsEntry[];
  /** Repo-relative POSIX base for bare specifiers. */
  baseUrlRel: string | null;
  /** Repo-relative POSIX roots merged for relative imports. */
  rootDirs?: string[];
}

interface SourceTsconfig {
  resolution: SourceResolution;
  references: string[];
}

function tsconfigPaths(
  absRoot: string,
  chain: TsconfigChain | null,
): Pick<SourceResolution, "pathsExact" | "pathsWildcard"> {
  const pathsExact = new Map<string, PathsEntry>();
  const pathsWildcard: PathsEntry[] = [];
  if (chain?.options["paths"] && typeof chain.options["paths"] === "object") {
    const base = chain.baseUrlAbs ?? chain.pathsBase ?? absRoot;
    const raw = chain.options["paths"] as Record<string, unknown>;
    for (const [pattern, targetsRaw] of Object.entries(raw)) {
      if (!Array.isArray(targetsRaw)) continue;
      const targets = targetsRaw
        .filter((t): t is string => typeof t === "string")
        .map((t) => toPosix(path.relative(absRoot, path.resolve(base, t))));
      const star = pattern.indexOf("*");
      const entry: PathsEntry = {
        pattern,
        prefix: star >= 0 ? pattern.slice(0, star) : pattern,
        suffix: star >= 0 ? pattern.slice(star + 1) : "",
        hasWildcard: star >= 0,
        targets,
      };
      if (star >= 0) pathsWildcard.push(entry);
      else pathsExact.set(pattern, entry);
    }
    pathsWildcard.sort((a, b) => b.prefix.length - a.prefix.length || a.pattern.localeCompare(b.pattern));
  }
  return { pathsExact, pathsWildcard };
}

function tsconfigModuleResolution(options: TsconfigChain["options"]): string | null {
  const resolution = options["moduleResolution"];
  if (typeof resolution === "string") return resolution.toLowerCase();
  const module = typeof options["module"] === "string" ? options["module"].toLowerCase() : null;
  return module === "nodenext" || module === "node16" || module === "node18" ? module : null;
}

function loadSourceTsconfig(cfg: WorkspaceConfig, configPath: string): SourceTsconfig {
  const cached = cfg.sourceTsconfigs.get(configPath);
  if (cached) return cached;
  const chain = readTsconfigChain(configPath, 0, new Set<string>(), cfg.watch);
  const roots = chain.options["rootDirs"];
  const project: SourceTsconfig = {
    references: chain.references ?? [],
    resolution: {
      configPath,
      ...tsconfigPaths(cfg.absRoot, chain),
      moduleResolution: tsconfigModuleResolution(chain.options),
      baseUrlRel: chain.baseUrlAbs === null ? null : toPosix(path.relative(cfg.absRoot, chain.baseUrlAbs)),
      ...(Array.isArray(roots) ? { rootDirs: roots.map((root: string) => toPosix(path.relative(cfg.absRoot, root))) } : {}),
    },
  };
  const maxCachedConfigs = 128;
  if (cfg.sourceTsconfigs.size >= maxCachedConfigs) {
    const oldest = cfg.sourceTsconfigs.keys().next().value;
    if (oldest !== undefined) cfg.sourceTsconfigs.delete(oldest);
  }
  cfg.sourceTsconfigs.set(configPath, project);
  return project;
}


