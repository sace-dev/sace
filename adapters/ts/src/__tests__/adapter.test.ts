import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { analyzeSymbol, importFiles, importRepo, parseSymbol, projectContainer, refreshRepoConfigIfChanged, tsgoInvocation, validateScoped, validateScopedTsgo } from "../ts_engine.js";
import { ExportGraph, getWorkspaceConfig, readTsconfigChain, refreshWorkspaceConfigIfChanged, resolveRepoRoot } from "../workspace.js";
import { renameSymbolBody } from "../rename.js";
import type { DependencyEdge, Snapshot, SymbolVersion } from "../protocol.js";
import type { ModuleExports } from "../workspace.js";

const HERE = path.dirname(fileURLToPath(import.meta.url));

const ADAPTER_ENTRY = path.resolve(HERE, "../index.js");

const scratchDirs: string[] = [];

process.on("exit", () => {
  for (const d of scratchDirs) fs.rmSync(d, { recursive: true, force: true });
});

function scratch(name: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `sace-ts-test-${name}-`));
  scratchDirs.push(dir);
  return dir;
}

function writeTree(root: string, files: Record<string, string>): void {
  for (const [rel, text] of Object.entries(files)) {
    const p = path.join(root, rel);
    fs.mkdirSync(path.dirname(p), { recursive: true });
    fs.writeFileSync(p, text, "utf8");
  }
}

function sym(snap: Snapshot, name: string): SymbolVersion {
  const hits = Object.values(snap.symbols).filter((s) => s.display_name === name);
  assert.equal(hits.length, 1, `expected exactly one symbol named ${name}, got ${hits.length}`);
  return hits[0]!;
}

function ctrByPath(snap: Snapshot, rel: string) {
  const c = Object.values(snap.containers).find((x) => x.path_meta === rel);
  assert.ok(c, `container ${rel} missing`);
  return c;
}

function edgeSet(refs: DependencyEdge[]): string[] {
  return refs.map((e) => `${e.kind}:${e.to}`).sort();
}

function withEnv<T>(vars: Record<string, string | undefined>, fn: () => T): T {
  const saved: Record<string, string | undefined> = {};
  for (const [k, v] of Object.entries(vars)) {
    saved[k] = process.env[k];
    if (v === undefined) delete process.env[k];
    else process.env[k] = v;
  }
  try {
    return fn();
  } finally {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
  }
}

// ── Monorepo fixture: tsconfig `paths` aliases, workspace packages, multi-hop barrels ────────

const MONOREPO: Record<string, string> = {
  "tsconfig.base.json": `{
  // Nx-style base config: comments and trailing commas must parse, and "/*" inside strings must survive.
  "compilerOptions": {
    "module": "esnext",
    "moduleResolution": "bundler",
    "strict": true,
    "baseUrl": ".",
    /* block comment */
    "paths": {
      "@command/domain-sync": ["libs/domain-sync/src/index.ts"],
      "@command/*": ["libs/*/src/index.ts"],
    },
  },
}
`,
  "tsconfig.json": `{ "extends": "./tsconfig.base.json", "include": ["libs", "apps", "packages"] }\n`,
  "libs/domain-sync/src/order-tree/log.ts": `export function logOrderTreeAtFacility(facility: string): string {
  return \`order-tree@\${facility}\`;
}

export interface OrderTreeLine {
  facility: string;
}
`,
  // Hop 2: named alias + `export *`, plus a cycle back to the package root.
  "libs/domain-sync/src/order-tree/index.ts": `export { logOrderTreeAtFacility as logTree } from "./log";
export * from "./log";
export * from "../index";
`,
  // Hop 1: package root barrel.
  "libs/domain-sync/src/index.ts": `export * from "./order-tree";
export * as orderTree from "./order-tree";
`,
  "libs/site-runtime/src/index.ts": `export const SITE_RUNTIME = "site";\n`,
  "packages/pkg-entry/package.json": `{ "name": "@other/pkg-entry", "exports": { ".": { "types": "./dist/index.d.ts", "import": "./dist/index.js" } } }\n`,
  "packages/pkg-entry/src/index.ts": `export function pkgEntry(): number {
  return 1;
}
`,
  "apps/site/src/helper.ts": `export function helper(n: number): number {
  return n + 1;
}
`,
  "apps/site/src/resend.ts": `import { readFileSync } from "node:fs";
import {
  logOrderTreeAtFacility,
  logTree,
  type OrderTreeLine,
} from "@command/domain-sync";
import { SITE_RUNTIME } from "@command/site-runtime";
import { pkgEntry } from "@other/pkg-entry";
import { missingThing } from "@command/does-not-exist";
import { ghost } from "./ghost";
import { notExported } from "@command/domain-sync";
import { helper } from "./helper";

export class PostgresOrderTreeSiteResend {
  run(line: OrderTreeLine): string {
    ghost();
    missingThing();
    notExported();
    readFileSync;
    logTree(SITE_RUNTIME);
    return logOrderTreeAtFacility(line.facility) + helper(pkgEntry());
  }
}
`,
};

function checkMonorepoSnapshot(snap: Snapshot, mode: string): void {
  const log = sym(snap, "logOrderTreeAtFacility");
  const resend = sym(snap, "PostgresOrderTreeSiteResend");
  const helper = sym(snap, "helper");
  const pkgEntry = sym(snap, "pkgEntry");
  const siteRuntime = sym(snap, "SITE_RUNTIME");
  const line = sym(snap, "OrderTreeLine");
  const edges = edgeSet(resend.refs);

  // #1 field-report gap: the caller through `@command/domain-sync` -> barrel -> barrel -> log.ts.
  assert.ok(edges.includes(`Calls:${log.symbol_id}`), `${mode}: alias + barrel caller edge missing: ${edges}`);
  assert.ok(edges.includes(`Calls:${helper.symbol_id}`), `${mode}: relative edge: ${edges}`);
  assert.ok(edges.includes(`Calls:${pkgEntry.symbol_id}`), `${mode}: package.json exports edge: ${edges}`);
  assert.ok(edges.includes(`References:${siteRuntime.symbol_id}`), `${mode}: wildcard alias edge: ${edges}`);
  assert.ok(edges.includes(`TypeRef:${line.symbol_id}`), `${mode}: type through barrel: ${edges}`);

  // Explicit blind spots instead of silently dropped edges; never for npm / node: imports.
  const unresolved = resend.refs.filter((e) => e.kind === "Unresolved").map((e) => e.to).sort();
  assert.deepEqual(
    unresolved,
    ["./ghost#ghost", "@command/does-not-exist#missingThing", "@command/domain-sync#notExported"].sort(),
    `${mode}: unresolved edges`,
  );

  // Barrels and alias targets ride in `dep_order` so dependency-closure slices carry them.
  const resendCtr = ctrByPath(snap, "apps/site/src/resend.ts");
  const barrel = ctrByPath(snap, "libs/domain-sync/src/index.ts");
  assert.ok(resendCtr.dep_order.some((d) => d.container_id === barrel.container_id), `${mode}: barrel dep`);
  const hop2 = ctrByPath(snap, "libs/domain-sync/src/order-tree/index.ts");
  assert.ok(barrel.dep_order.some((d) => d.container_id === hop2.container_id), `${mode}: re-export dep`);
  // Workspace-alias imports stay verbatim (never rewritten to relative paths).
  assert.ok(resendCtr.external_imports?.some((l) => l.includes(`from "@command/domain-sync"`)));
}

test("tsconfig paths + package.json exports + multi-hop cyclic barrels resolve in full-checker mode", () => {
  const root = scratch("mono-full");
  writeTree(root, MONOREPO);
  const snap = importRepo(root);
  checkMonorepoSnapshot(snap, "full");

  // analyze_symbol re-derives exactly the imported refs (resolved AND unresolved).
  const resend = sym(snap, "PostgresOrderTreeSiteResend");
  assert.deepEqual(edgeSet(analyzeSymbol(snap, resend.symbol_id).refs), edgeSet(resend.refs));
});

test("streaming importer resolves the same edges as the full checker", () => {
  const root = scratch("mono-stream");
  writeTree(root, MONOREPO);
  const full = importRepo(root);
  const streaming = withEnv({ SACE_TS_STREAMING_THRESHOLD: "0" }, () => importRepo(root));
  checkMonorepoSnapshot(streaming, "streaming");
  const r1 = sym(full, "PostgresOrderTreeSiteResend");
  const r2 = sym(streaming, "PostgresOrderTreeSiteResend");
  assert.equal(r1.symbol_id, r2.symbol_id);
  assert.deepEqual(edgeSet(r2.refs), edgeSet(r1.refs));
  // analyze_symbol after a streaming import keeps the alias edge too.
  assert.deepEqual(edgeSet(analyzeSymbol(streaming, r2.symbol_id).refs), edgeSet(r2.refs));
});

/** Rebuild `StdioAdapter::slice_closure` (dep_order + refs closure) from one seed container. */
function sliceClosure(snap: Snapshot, seed: string): Snapshot {
  const wanted = new Set([seed]);
  const frontier = [seed];
  while (frontier.length > 0) {
    const cid = frontier.pop()!;
    const ctr = snap.containers[cid];
    if (!ctr) continue;
    for (const d of ctr.dep_order) {
      if (!wanted.has(d.container_id)) {
        wanted.add(d.container_id);
        frontier.push(d.container_id);
      }
    }
    for (const sid of ctr.members) {
      for (const e of snap.symbols[sid]?.refs ?? []) {
        const t = snap.symbols[e.to];
        if (t && !wanted.has(t.container_id)) {
          wanted.add(t.container_id);
          frontier.push(t.container_id);
        }
      }
    }
  }
  const containers = Object.fromEntries(Object.entries(snap.containers).filter(([id]) => wanted.has(id)));
  const symbols = Object.fromEntries(Object.entries(snap.symbols).filter(([, sv]) => wanted.has(sv.container_id)));
  return { snapshot_id: snap.snapshot_id, symbols, containers };
}

test("analyze_symbol on a >64-container dependency-closure slice keeps alias + barrel edges", () => {
  const root = scratch("mono-sliced");
  const padding: Record<string, string> = {};
  for (let i = 0; i < 80; i++) padding[`libs/pad/src/p${i}.ts`] = `export const pad${i} = ${i};\n`;
  writeTree(root, { ...MONOREPO, ...padding });
  for (const threshold of [undefined, "0"]) {
    const snap = withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => importRepo(root));
    assert.ok(Object.keys(snap.containers).length > 64);
    const resend = sym(snap, "PostgresOrderTreeSiteResend");
    const slice = sliceClosure(snap, resend.container_id);
    assert.ok(Object.keys(slice.containers).length < 20, `slice stays small: ${Object.keys(slice.containers).length}`);
    assert.ok(slice.containers[ctrByPath(snap, "libs/domain-sync/src/index.ts").container_id], "barrel in slice");
    assert.deepEqual(
      edgeSet(analyzeSymbol(slice, resend.symbol_id).refs),
      edgeSet(resend.refs),
      `threshold=${threshold ?? "default"}`,
    );
  }
});

test("streaming importFiles (incremental) matches a full streaming import through barrels", () => {
  const root = scratch("mono-incremental");
  writeTree(root, MONOREPO);
  withEnv({ SACE_TS_STREAMING_THRESHOLD: "0" }, () => {
    const full = importRepo(root);
    const part = importFiles(root, ["apps/site/src/resend.ts"]);
    assert.deepEqual(Object.values(part.containers).map((c) => c.path_meta), ["apps/site/src/resend.ts"]);
    const a = sym(full, "PostgresOrderTreeSiteResend");
    const b = sym(part, "PostgresOrderTreeSiteResend");
    assert.deepEqual(b, a);
    assert.deepEqual(ctrByPath(part, "apps/site/src/resend.ts"), ctrByPath(full, "apps/site/src/resend.ts"));
  });
  // Full-checker incremental import agrees too.
  const full = importRepo(root);
  const part = importFiles(root, ["apps/site/src/resend.ts"]);
  assert.deepEqual(sym(part, "PostgresOrderTreeSiteResend"), sym(full, "PostgresOrderTreeSiteResend"));
});

test("export graph is cycle-safe and follows `export { a as b }` / `export *` chains", () => {
  const mods = new Map<string, ModuleExports>();
  const mk = (local: Record<string, string>, reexports: ModuleExports["reexports"]): ModuleExports => ({
    local: new Map(Object.entries(local).map(([k, id]) => [k, [{ id, ns: "value" }]])),
    decls: new Map(Object.entries(local).map(([k, id]) => [k, [{ id, ns: "value" }]])),
    reexports,
    imports: new Map(),
  });
  const star = (targetRel: string) => ({ spec: targetRel, external: false, targetRel, star: true, nsName: null, names: [] });
  mods.set("a", mk({}, [star("b"), star("c")]));
  mods.set("b", mk({}, [star("a")])); // a <-> b cycle
  mods.set("c", mk({}, [{ spec: "./d", external: false, targetRel: "d", star: false, nsName: null, names: [{ exported: "renamed", imported: "orig" }] }]));
  mods.set("d", mk({ orig: "sym_orig" }, []));
  const g = new ExportGraph((rel) => mods.get(rel));
  // b is resolved first through the cycle; the miss inside the cycle must not be memoized.
  assert.equal(g.resolveExport("b", "renamed")?.[0]?.id, "sym_orig");
  assert.equal(g.resolveExport("a", "renamed")?.[0]?.id, "sym_orig");
  assert.equal(g.resolveExport("a", "nothing"), null);
  assert.equal(g.resolveExport("b", "nothing"), null);
});

test("tsconfig chain parsing keeps `/*` inside strings and tolerates comments + trailing commas", () => {
  const root = scratch("tsconfig");
  writeTree(root, { "tsconfig.base.json": MONOREPO["tsconfig.base.json"]!, "tsconfig.json": MONOREPO["tsconfig.json"]! });
  const chain = readTsconfigChain(path.join(root, "tsconfig.json"));
  assert.deepEqual(chain.options["paths"], {
    "@command/domain-sync": ["libs/domain-sync/src/index.ts"],
    "@command/*": ["libs/*/src/index.ts"],
  });
  assert.equal(chain.options["moduleResolution"], "bundler");
  assert.equal(fs.realpathSync(chain.baseUrlAbs!), fs.realpathSync(root));
});

// ── Projection keeps the repository's import style ─────────────────────────────────────────

test("projection keeps external import order and extensionless specifiers in a bundler repo", () => {
  const root = scratch("ext-none");
  const checkout = `import { z } from "zod";
import fs from "node:fs";
import type { Money } from "./money";
import { add } from "./math";

export function total(m: Money): number {
  return add(m.cents, z.number().parse(1)) + fs.constants.F_OK;
}
`;
  writeTree(root, {
    "tsconfig.json": `{ "compilerOptions": { "module": "esnext", "moduleResolution": "bundler", "strict": true } }\n`,
    "src/money.ts": "export interface Money {\n  cents: number;\n}\n",
    "src/math.ts": "export function add(a: number, b: number): number {\n  return a + b;\n}\n",
    "src/checkout.ts": checkout,
  });
  const snap = importRepo(root);
  const ctr = ctrByPath(snap, "src/checkout.ts");
  assert.deepEqual(ctr.external_imports, [`import { z } from "zod";`, `import fs from "node:fs";`]);
  const text = projectContainer(snap, ctr.container_id).files["src/checkout.ts"]!;
  assert.ok(text.includes(`import { z } from "zod";\nimport fs from "node:fs";\n`), text);
  assert.ok(text.includes(`import { add } from "./math";\n`), text);
  assert.ok(text.includes(`import type { Money } from "./money";\n`), text);
  assert.ok(!text.includes(".js\""), `no .js appended in an extensionless repo:\n${text}`);
  // Extensionless relative imports type-check (Bundler resolution); only the uninstalled npm
  // packages of this throwaway fixture are reported.
  const diags = validateScoped(snap, [sym(snap, "total").symbol_id]);
  assert.deepEqual(
    diags.filter((d) => !/Cannot find module '(?:zod|node:fs)'/.test(d.message)),
    [],
    JSON.stringify(diags),
  );
});

test("projection keeps `.js` specifiers in a NodeNext repo", () => {
  const root = scratch("ext-js");
  writeTree(root, {
    "tsconfig.json": `{ "compilerOptions": { "module": "nodenext", "moduleResolution": "nodenext", "strict": true } }\n`,
    "src/math.ts": "export function add(a: number, b: number): number {\n  return a + b;\n}\n",
    "src/main.ts": `import { add } from "./math.js";\n\nexport function two(): number {\n  return add(1, 1);\n}\n`,
  });
  const snap = importRepo(root);
  const ctr = ctrByPath(snap, "src/main.ts");
  const text = projectContainer(snap, ctr.container_id).files["src/main.ts"]!;
  assert.ok(text.includes(`import { add } from "./math.js";\n`), text);
});

test("projection keeps explicit `.ts` relative specifiers verbatim (Node 24 type stripping) in full and streaming mode", () => {
  const root = scratch("ext-ts");
  writeTree(root, {
    "package.json": `{ "name": "node24-fixture", "type": "module" }\n`,
    "tsconfig.json": `{ "compilerOptions": { "module": "nodenext", "moduleResolution": "nodenext", "allowImportingTsExtensions": true, "noEmit": true, "strict": true } }\n`,
    "src/types.ts": "export interface Asset {\n  id: string;\n}\n",
    "src/assets.ts": `import type { Asset } from "./types.ts";\n\nexport function fetchProjectAssets(projectId: string): Asset[] {\n  return [{ id: projectId }];\n}\n`,
    "src/main.ts": `import { fetchProjectAssets } from "./assets.ts";\nimport type { Asset } from "./types.ts";\n\nexport function firstAsset(): Asset | undefined {\n  return fetchProjectAssets("p")[0];\n}\n`,
    // The rest of the repo uses NodeNext `.js` specifiers, so the repo-wide majority style is `.js`.
    "src/math.ts": "export function add(a: number, b: number): number {\n  return a + b;\n}\n",
    "src/one.ts": `import { add } from "./math.js";\n\nexport const one = add(0, 1);\n`,
    "src/two.ts": `import { add } from "./math.js";\n\nexport const two = add(1, 1);\n`,
    "src/three.ts": `import { add } from "./math.js";\n\nexport const three = add(1, 2);\n`,
  });
  for (const threshold of [undefined, "0"]) {
    const mode = threshold === undefined ? "full" : "streaming";
    withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => {
      const snap = importRepo(root);
      const project = (rel: string): string => projectContainer(snap, ctrByPath(snap, rel).container_id).files[rel]!;
      const main = project("src/main.ts");
      assert.ok(main.includes(`import { fetchProjectAssets } from "./assets.ts";\n`), `${mode}:\n${main}`);
      assert.ok(main.includes(`import type { Asset } from "./types.ts";\n`), `${mode}:\n${main}`);
      assert.ok(!main.includes(`"./assets.js"`) && !main.includes(`"./types.js"`), `${mode}:\n${main}`);
      assert.ok(project("src/assets.ts").includes(`import type { Asset } from "./types.ts";\n`), mode);
      assert.ok(project("src/one.ts").includes(`import { add } from "./math.js";\n`), `${mode}: .js files keep .js`);
      // The `.ts` specifier still resolves: the edge exists and the edited file type-checks.
      const first = sym(snap, "firstAsset");
      assert.ok(edgeSet(first.refs).includes(`Calls:${sym(snap, "fetchProjectAssets").symbol_id}`), `${mode}: ${edgeSet(first.refs)}`);
      assert.deepEqual(validateScoped(snap, [first.symbol_id]), [], `${mode}: tsc`);
      assert.deepEqual(validateScopedTsgo(snap, [first.symbol_id]), [], `${mode}: tsgo`);
    });
  }
});

test("side-effect `.ts` imports stay verbatim and tsgo accepts `.ts` specifiers in a Node 24 repo without tsconfig", () => {
  const root = scratch("ext-ts-side");
  writeTree(root, {
    "package.json": `{ "name": "node24-plain", "type": "module" }\n`,
    "src/setup.ts": "export const ready = true;\n",
    "src/assets.ts": "export function fetchProjectAssets(projectId: string): string[] {\n  return [projectId];\n}\n",
    "src/side.ts": `import "./setup.ts";\n\nexport const side = 1;\n`,
    "src/main.ts": `import "./setup.ts";\nimport { fetchProjectAssets } from "./assets.ts";\n\nexport function count(): number {\n  return fetchProjectAssets("p").length;\n}\n`,
    // The rest of the repo uses `.js` specifiers, so the repo-wide majority style is `.js`.
    "src/math.ts": "export function add(a: number, b: number): number {\n  return a + b;\n}\n",
    "src/one.ts": `import { add } from "./math.js";\n\nexport const one = add(0, 1);\n`,
    "src/two.ts": `import { add } from "./math.js";\n\nexport const two = add(1, 1);\n`,
  });
  for (const threshold of [undefined, "0"]) {
    const mode = threshold === undefined ? "full" : "streaming";
    withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => {
      const snap = importRepo(root);
      const project = (rel: string): string => projectContainer(snap, ctrByPath(snap, rel).container_id).files[rel]!;
      const side = project("src/side.ts");
      assert.ok(side.includes(`import "./setup.ts";\n`) && !side.includes(`"./setup.js"`), `${mode}:\n${side}`);
      const main = project("src/main.ts");
      assert.equal(main.split(`import "./setup.ts";\n`).length, 2, `${mode}: exactly one side-effect line:\n${main}`);
      assert.ok(main.includes(`import { fetchProjectAssets } from "./assets.ts";\n`), `${mode}:\n${main}`);
      const setupCtr = ctrByPath(snap, "src/setup.ts").container_id;
      assert.ok(ctrByPath(snap, "src/side.ts").dep_order.some((d) => d.container_id === setupCtr), `${mode}: setup stays a dependency`);
      const count = sym(snap, "count");
      assert.deepEqual(edgeSet(analyzeSymbol(snap, count.symbol_id).refs), edgeSet(count.refs), `${mode}: analyze_symbol`);
      assert.deepEqual(validateScoped(snap, [count.symbol_id]), [], `${mode}: tsc`);
      assert.deepEqual(validateScopedTsgo(snap, [count.symbol_id]), [], `${mode}: tsgo without a tsconfig`);
    });
  }
});

test("new derived imports follow a container's explicit `.ts` specifier style in a `.js`-majority NodeNext repo", () => {
  const root = scratch("ext-ts-derived");
  writeTree(root, {
    "package.json": `{ "name": "node24-derived", "type": "module" }\n`,
    "tsconfig.json": `{ "compilerOptions": { "module": "nodenext", "moduleResolution": "nodenext", "allowImportingTsExtensions": true, "noEmit": true, "strict": true } }\n`,
    "src/assets.ts": "export function fetchProjectAssets(projectId: string): string[] {\n  return [projectId];\n}\n",
    "src/view.tsx": "export function label(n: number): string {\n  return String(n);\n}\n",
    "src/main.ts": `import { fetchProjectAssets } from "./assets.ts";\n\nexport function count(): number {\n  return fetchProjectAssets("p").length;\n}\n`,
    "src/math.ts": "export function add(a: number, b: number): number {\n  return a + b;\n}\n",
    "src/one.ts": `import { add } from "./math.js";\n\nexport const one = add(0, 1);\n`,
    "src/two.ts": `import { add } from "./math.js";\n\nexport const two = add(1, 1);\n`,
  });
  for (const threshold of [undefined, "0"]) {
    const mode = threshold === undefined ? "full" : "streaming";
    withEnv({ SACE_TS_STREAMING_THRESHOLD: threshold }, () => {
      const snap = importRepo(root);
      const project = (rel: string): string => projectContainer(snap, ctrByPath(snap, rel).container_id).files[rel]!;
      // An agent edit makes `count` (in a `.ts`-style file) and `one` (in a `.js`-style file) use new names.
      sym(snap, "count").refs.push(
        { kind: "Calls", to: sym(snap, "add").symbol_id },
        { kind: "Calls", to: sym(snap, "label").symbol_id },
      );
      sym(snap, "one").refs.push({ kind: "Calls", to: sym(snap, "label").symbol_id });
      const main = project("src/main.ts");
      assert.ok(main.includes(`import { fetchProjectAssets } from "./assets.ts";\n`), `${mode}:\n${main}`);
      assert.ok(main.includes(`import { add } from "./math.ts";\n`), `${mode}: derived import keeps .ts:\n${main}`);
      assert.ok(main.includes(`import { label } from "./view.tsx";\n`), `${mode}: derived import keeps .tsx:\n${main}`);
      assert.ok(!main.includes(`.js"`), `${mode}:\n${main}`);
      const one = project("src/one.ts");
      assert.ok(one.includes(`import { add } from "./math.js";\n`), `${mode}:\n${one}`);
      assert.ok(one.includes(`import { label } from "./view.js";\n`), `${mode}: .js files keep deriving .js:\n${one}`);
    });
  }
});

// ── .gitignore ──────────────────────────────────────────────────────────────────────────────

function gitAvailable(): boolean {
  try {
    execFileSync("git", ["--version"], { stdio: "ignore" });
    return true;
  } catch {
    return false;
  }
}

test("import respects .gitignore (nested + root) by default and SACE_RESPECT_GITIGNORE=0 walks", { skip: !gitAvailable() }, () => {
  const root = scratch("gitignore");
  writeTree(root, {
    ".gitignore": "generated/\n",
    "src/app.ts": "export const app = 1;\n",
    "src/nested/.gitignore": "local-*.ts\n",
    "src/nested/keep.ts": "export const keep = 1;\n",
    "src/nested/local-scratch.ts": "export const scratch = 1;\n",
    "generated/big.ts": "export const generated = 1;\n",
    "cdk.out/asset.ts": "export const asset = 1;\n",
    "src/gone.ts": "export const gone = 1;\n",
  });
  execFileSync("git", ["init", "-q"], { cwd: root });
  execFileSync("git", ["add", "src/gone.ts"], { cwd: root });
  fs.rmSync(path.join(root, "src/gone.ts"));

  const paths = (snap: Snapshot): string[] => Object.values(snap.containers).map((c) => c.path_meta).sort();
  assert.deepEqual(paths(importRepo(root)), ["cdk.out/asset.ts", "src/app.ts", "src/nested/keep.ts"]);
  // Standalone compatibility switch disables the Git listing.
  assert.deepEqual(
    withEnv({ SACE_RESPECT_GITIGNORE: "0" }, () => paths(importRepo(root))),
    ["cdk.out/asset.ts", "generated/big.ts", "src/app.ts", "src/nested/keep.ts", "src/nested/local-scratch.ts"],
  );
  // SACE_EXCLUDE still applies in git mode.
  assert.deepEqual(withEnv({ SACE_EXCLUDE: "nested" }, () => paths(importRepo(root))), ["cdk.out/asset.ts", "src/app.ts"]);
});

// ── Default exclusions never hide business code ─────────────────────────────────────────────

test("source under ambiguous directory names is importable, and host manifests are authoritative", () => {
  const root = scratch("reports-dir");
  writeTree(root, {
    "src/billing/reports/aging-report.service.ts": "export function agingReport(days: number): number {\n  return days;\n}\n",
    "src/billing/reports/index.ts": `export { agingReport } from "./aging-report.service";\n`,
    "reports/summary.ts": "export const summary = 1;\n",
    "src/app.ts": "export const app = 1;\n",
    "coverage/lcov-report/cov.ts": "export const cov = 1;\n",
    "playwright-report/trace.ts": "export const pw = 1;\n",
    "test-results/run.ts": "export const tr = 1;\n",
    "dist/out.ts": "export const distOut = 1;\n",
    "build/out.ts": "export const buildOut = 1;\n",
    "node_modules/pkg/index.ts": "export const nm = 1;\n",
    ".next/server.ts": "export const next = 1;\n",
  });
  const expected = [
    ".next/server.ts",
    "build/out.ts",
    "coverage/lcov-report/cov.ts",
    "dist/out.ts",
    "playwright-report/trace.ts",
    "reports/summary.ts",
    "src/app.ts",
    "src/billing/reports/aging-report.service.ts",
    "src/billing/reports/index.ts",
    "test-results/run.ts",
  ];
  const paths = (snap: Snapshot): string[] => Object.values(snap.containers).map((c) => c.path_meta).sort();

  // Recursive walk (no git repository).
  const walked = withEnv({ SACE_RESPECT_GITIGNORE: "0" }, () => importRepo(root));
  assert.deepEqual(paths(walked), expected);
  assert.equal(sym(walked, "agingReport").container_id, ctrByPath(walked, "src/billing/reports/aging-report.service.ts").container_id);

  // Git-tracked files can sit even under a package directory.
  if (gitAvailable()) {
    execFileSync("git", ["init", "-q"], { cwd: root });
    execFileSync("git", ["add", "-A", "-f"], { cwd: root });
    const tracked = importRepo(root);
    assert.deepEqual(paths(tracked), [...expected, "node_modules/pkg/index.ts"].sort());
    assert.deepEqual(paths(importRepo(root, ["build/out.ts", "src/app.ts"])), ["build/out.ts", "src/app.ts"]);
    assert.deepEqual(paths(importFiles(root, ["build/out.ts", "src/app.ts"], ["src/app.ts"])), ["src/app.ts"]);
    assert.ok(sym(tracked, "agingReport").body.startsWith("export function agingReport("));
  }
});

// ── Exact declaration lines ─────────────────────────────────────────────────────────────────

test("explicitly scoped declaration files are available to dependency reads", () => {
  const root = scratch("dependency-declaration");
  writeTree(root, {
    "pkg/index.d.ts": "export declare function query(input: string): number;\n",
    "pkg/other.d.ts": "export declare function unrelated(): void;\n",
  });
  const requested = ["pkg/index.d.ts", "pkg/other.d.ts"];
  const allowed = ["pkg/index.d.ts"];
  const result = importFiles(root, requested, allowed);
  assert.deepEqual(Object.values(result.containers).map((container) => container.path_meta), allowed);
  assert.match(sym(result, "query").body, /declare function query/);
  assert.deepEqual(Object.keys(importRepo(root).containers), []);
});

test("imported symbols carry the exact 1-based declaration line of the original source (full, streaming, incremental)", () => {
  // Built line by line so every expected number is derived, not hand-counted.
  const lines: string[] = [
    "// Project assets service.",
    "/* eslint-disable max-lines */",
    "",
    `import { readFileSync } from "node:fs";`,
    `import type { Asset } from "./types";`,
    `import { normalize } from "./normalize";`,
    "",
    "/** Default page size. */",
    "export const PAGE_SIZE = 50,",
    "  MAX_PAGES = 4;",
    "",
    "// clamps a page size",
    "function clamp(n: number): number {",
    "  return Math.min(n, PAGE_SIZE * MAX_PAGES);",
    "}",
    "",
    "export interface AssetPage {",
    "  items: Asset[];",
    "}",
    "",
    "export type AssetId = string;",
    "",
  ];
  while (lines.length < 40) lines.push(lines.length % 2 === 0 ? "" : `// note ${lines.length}`);
  lines.push(
    "/**",
    " * Loads every asset of one project.",
    " * @param projectId the project",
    " */",
  );
  while (lines.length < 46) lines.push("");
  lines.push(
    "export async function fetchProjectAssets(projectId: string): Promise<AssetPage> {",
    "  const raw = readFileSync(projectId, \"utf8\");",
    "  return { items: [normalize(raw)].slice(0, clamp(1)) };",
    "}",
    "",
    "export class AssetCache {",
    "  size = 0;",
    "}",
    "",
    "export default fetchProjectAssets;",
  );
  const text = `${lines.join("\n")}\n`;
  const lineOf = (needle: string): number => {
    const idx = lines.findIndex((l) => l.startsWith(needle));
    assert.ok(idx >= 0, needle);
    return idx + 1;
  };
  const expected: Record<string, number> = {
    PAGE_SIZE: lineOf("export const PAGE_SIZE"),
    MAX_PAGES: lineOf("  MAX_PAGES"),
    clamp: lineOf("function clamp"),
    AssetPage: lineOf("export interface AssetPage"),
    AssetId: lineOf("export type AssetId"),
    fetchProjectAssets: lineOf("export async function fetchProjectAssets"),
    AssetCache: lineOf("export class AssetCache"),
  };
  assert.equal(expected["fetchProjectAssets"], 47, "fixture preserves expected declaration line (line 47)");

  const root = scratch("decl-lines");
  writeTree(root, {
    "tsconfig.json": `{ "compilerOptions": { "strict": true, "module": "esnext", "moduleResolution": "bundler" } }\n`,
    "src/types.ts": "export interface Asset {\n  id: string;\n}\n",
    "src/normalize.ts": "export function normalize(raw: string): { id: string } {\n  return { id: raw };\n}\n",
    "src/assets.ts": text,
  });
  const lineOfSym = (sv: SymbolVersion): number | undefined => (sv as SymbolVersion & { source_line?: number }).source_line;
  const check = (snap: Snapshot, mode: string): void => {
    for (const [name, line] of Object.entries(expected)) {
      assert.equal(lineOfSym(sym(snap, name)), line, `${mode}: ${name}`);
    }
    const ctr = ctrByPath(snap, "src/assets.ts");
    const dflt = ctr.members.map((id) => snap.symbols[id]!).find((sv) => sv.kind === "default_export");
    assert.ok(dflt, `${mode}: default export symbol`);
    assert.equal(lineOfSym(dflt), lineOf("export default fetchProjectAssets"), `${mode}: default export`);
    assert.equal(lineOfSym(sym(snap, "normalize")), 1, `${mode}: first line of another file`);
  };
  check(importRepo(root), "full");
  check(importFiles(root, ["src/assets.ts", "src/normalize.ts"]), "full incremental");
  withEnv({ SACE_TS_STREAMING_THRESHOLD: "0" }, () => {
    check(importRepo(root), "streaming");
    check(importFiles(root, ["src/assets.ts", "src/normalize.ts"]), "streaming incremental");
  });
});

// ── Deleted symbols never trigger a "files list is empty" typecheck ─────────────────────────

test("validate_scoped of only tombstoned symbols returns no diagnostics (tsc and tsgo)", () => {
  const root = scratch("tombstone");
  writeTree(root, {
    "src/a.ts": "export function gone(): number {\n  return 1;\n}\n",
    "src/b.ts": "export function stays(): number {\n  return 2;\n}\n",
  });
  const snap = importRepo(root);
  const gone = sym(snap, "gone");
  const overlay: Snapshot = {
    ...snap,
    symbols: { ...snap.symbols, [gone.symbol_id]: { ...gone, alive: false } },
  };
  assert.deepEqual(validateScoped(overlay, [gone.symbol_id]), []);
  assert.deepEqual(validateScopedTsgo(overlay, [gone.symbol_id]), []);
  assert.deepEqual(validateScopedTsgo(overlay, ["sym_does_not_exist"]), []);
});

// ── Test-block labels ───────────────────────────────────────────────────────────────────────

test("top-level test blocks get readable, unique, deterministic names", () => {
  const root = scratch("labels");
  const spec = `import { describe, it, test } from "vitest";

describe("loader pairing", () => {
  it("rejects stale", () => {});
});

describe("loader pairing", () => {});

test.each([1, 2])("handles %s", (n) => {});

it.only(\`template name\`, () => {});

console.log("side effect");

[1, 2].forEach(() => {});
`;
  writeTree(root, { "src/loader.test.ts": spec });
  const snap = importRepo(root);
  const ctr = ctrByPath(snap, "src/loader.test.ts");
  const members = ctr.members.map((id) => snap.symbols[id]!);
  assert.deepEqual(
    members.map((m) => m.display_name),
    [
      `describe("loader pairing")`,
      `describe("loader pairing") #2`,
      `test.each()("handles %s")`,
      `it.only("template name")`,
      `console.log("side effect")`,
      "__init_6",
    ],
  );
  // `symbol_id` derivation is unchanged (`<path>:init:<rank>`), so ids stay stable across versions.
  const expectedId = `sym_${crypto.createHash("sha256").update("src/loader.test.ts:init:1", "utf8").digest("hex").slice(0, 12)}`;
  assert.equal(members[0]!.symbol_id, expectedId);
  // Round-trip: the projected file still contains every body verbatim, and re-import is identical.
  const text = projectContainer(snap, ctr.container_id).files["src/loader.test.ts"]!;
  for (const m of members) assert.ok(text.includes(m.body));
  const again = importRepo(root);
  assert.deepEqual(
    ctrByPath(again, "src/loader.test.ts").members.map((id) => again.symbols[id]!.display_name),
    members.map((m) => m.display_name),
  );
});

// ── rename_symbol_body ──────────────────────────────────────────────────────────────────────

test("rename_symbol_body renames only genuine identifiers", () => {
  const body = `export function orderTotal(items: Item[]): number {
  // orderTotal in a comment stays
  const label = "orderTotal";
  const t = \`orderTotal=\${orderTotal(items.slice(1))}\`;
  const o = { orderTotal: 1, orderTotalExtra: 2 };
  const re = /orderTotal/g;
  return items.length === 0 ? 0 : orderTotal(items.slice(1)) + o.orderTotal + orderTotalExtra;
}`;
  const r = renameSymbolBody(body, "orderTotal", "computeOrderTotal", true);
  assert.equal(r.replacements, 3);
  assert.equal(
    r.body,
    `export function computeOrderTotal(items: Item[]): number {
  // orderTotal in a comment stays
  const label = "orderTotal";
  const t = \`orderTotal=\${computeOrderTotal(items.slice(1))}\`;
  const o = { orderTotal: 1, orderTotalExtra: 2 };
  const re = /orderTotal/g;
  return items.length === 0 ? 0 : computeOrderTotal(items.slice(1)) + o.orderTotal + orderTotalExtra;
}`,
  );
});

test("rename_symbol_body handles callers, imports, shorthand properties and shadowing", () => {
  const caller = `export function checkout(cart: Cart): Receipt {
  const total = calc(cart);
  const nested = (calc: number) => calc * 2;
  function inner() {
    const calc = 3;
    return calc;
  }
  return { total, calc, fn: calc, nested: nested(1) + inner() };
}`;
  const r = renameSymbolBody(caller, "calc", "calculateTotal", false);
  assert.equal(
    r.body,
    `export function checkout(cart: Cart): Receipt {
  const total = calculateTotal(cart);
  const nested = (calc: number) => calc * 2;
  function inner() {
    const calc = 3;
    return calc;
  }
  return { total, calc: calculateTotal, fn: calculateTotal, nested: nested(1) + inner() };
}`,
  );
  assert.equal(r.replacements, 3);

  const imp = renameSymbolBody(`import { calc, other } from "./calc.js";`, "calc", "calculateTotal", false);
  assert.equal(imp.body, `import { calculateTotal, other } from "./calc.js";`);
  const aliased = renameSymbolBody(`import { calc as c } from "./calc.js";`, "calc", "calculateTotal", false);
  assert.equal(aliased.body, `import { calculateTotal as c } from "./calc.js";`);

  const tsx = renameSymbolBody(`export const View = () => <Calc value={Calc.x}>{"Calc"}</Calc>;`, "Calc", "Calculator", false);
  assert.equal(tsx.body, `export const View = () => <Calculator value={Calculator.x}>{"Calc"}</Calculator>;`);

  assert.throws(() => renameSymbolBody("calc()", "calc", "not valid", false));
  assert.deepEqual(renameSymbolBody("other()", "calc", "x", false), { body: "other()", replacements: 0 });
});

// ── No leaked sace-tsgo-* dirs ──────────────────────────────────────────────────────────────

/** Run the real sidecar; returns its reply lines and the `sace-tsgo-*` dirs that existed before shutdown. */
function runSidecar(
  tmpDir: string,
  requests: unknown[],
  signal?: NodeJS.Signals,
): Promise<{ lines: string[]; during: string[] }> {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [ADAPTER_ENTRY], {
      env: { ...process.env, TMPDIR: tmpDir, TMP: tmpDir, TEMP: tmpDir },
      stdio: ["pipe", "pipe", "inherit"],
    });
    const lines: string[] = [];
    let during: string[] = [];
    let buf = "";
    child.stdout.on("data", (d: Buffer) => {
      buf += d.toString("utf8");
      let i: number;
      while ((i = buf.indexOf("\n")) >= 0) {
        lines.push(buf.slice(0, i));
        buf = buf.slice(i + 1);
        if (lines.length === requests.length) {
          during = fs.readdirSync(tmpDir).filter((n) => n.startsWith("sace-tsgo-"));
          if (signal) child.kill(signal);
          else child.stdin.end();
        }
      }
    });
    child.on("error", reject);
    child.on("exit", () => resolve({ lines, during }));
    for (const r of requests) child.stdin.write(`${JSON.stringify(r)}\n`);
  });
}

for (const mode of ["stdin EOF", "SIGTERM"] as const) {
  // Windows has no catchable SIGTERM: `kill("SIGTERM")` terminates the process outright, so no
  // handler can clean up there. The stdin-EOF case still runs on every platform.
  const skip = mode === "SIGTERM" && process.platform === "win32" ? "no catchable SIGTERM on Windows" : false;
  test(`sidecar removes its sace-tsgo-* overlay dir on ${mode}`, { skip }, async () => {
    const root = scratch("leak-repo");
    writeTree(root, { "src/a.ts": "export function a(): number {\n  return 1;\n}\n" });
    const tmpDir = scratch("leak-tmp");
    const snap = importRepo(root);
    const id = sym(snap, "a").symbol_id;
    const { lines, during } = await runSidecar(
      tmpDir,
      [
        { id: 1, method: "import_repo", params: { repo_root: root } },
        { id: 2, method: "validate_scoped", params: { snapshot: snap, to_check: [id], engine: "tsgo" } },
      ],
      mode === "SIGTERM" ? "SIGTERM" : undefined,
    );
    assert.equal(lines.length, 2);
    for (const l of lines) assert.equal((JSON.parse(l) as { ok: boolean }).ok, true, l);
    assert.equal(during.length, 1, "the tsgo overlay dir must exist while the sidecar runs");
    const leftovers = fs.readdirSync(tmpDir).filter((n) => n.startsWith("sace-tsgo-"));
    assert.deepEqual(leftovers, []);
  });
}

test("JSDoc / leading comments stay in bodies, fill `doc`, and survive import -> project -> re-import", () => {
  // Built from parts so neither SACE's banner stripper nor its contract scanner reacts to this file.
  const banner = ["GENERATED", "BY", "SACE"].join(" ");
  const directive = ["@sace-contract", "Quote", "producer"].join(" ");
  const files: Record<string, string> = {
    "tsconfig.json": `{ "compilerOptions": { "strict": true, "module": "esnext", "moduleResolution": "bundler" } }\n`,
    "src/money.ts": `import * as fs from "node:fs";

/**
 * Integer cents — never floats.
 * @param cents amount in cents
 */
export function money(cents: number): number {
  return cents;
}

// plain line comment
/* block comment */
export interface Quote {
  /** inner field doc stays in the body only */
  total: number;
}

/** ${directive}
 * Quote id.
 */
export const QUOTE_ID = "q", OTHER = 2;

export type Fs = typeof fs;
`,
    // No header imports: the projection banner sits directly above the first member.
    "src/plain.ts": "/** First doc. */\nexport const FIRST = 1;\n",
  };
  const root = scratch("jsdoc");
  writeTree(root, files);
  const snap = importRepo(root);

  const money = sym(snap, "money");
  assert.ok(money.body.startsWith("/**\n * Integer cents — never floats.\n"), money.body);
  assert.equal(money.doc, "Integer cents — never floats.\n@param cents amount in cents");
  assert.ok(!money.contract.surface.includes("Integer cents"), "a doc never changes the contract");

  const quote = sym(snap, "Quote");
  assert.ok(quote.body.startsWith("// plain line comment\n/* block comment */\nexport interface Quote {"), quote.body);
  assert.equal(quote.doc, "");
  assert.ok(!quote.contract.surface.includes("plain line comment"));

  const quoteId = sym(snap, "QUOTE_ID");
  assert.ok(quoteId.body.startsWith(`/** ${directive}\n`), "the directive stays in the body");
  assert.equal(quoteId.doc, "Quote id.", "the directive never reaches `doc`");
  assert.equal(sym(snap, "OTHER").body, "export const OTHER = 2;");
  assert.equal(sym(snap, "OTHER").doc, "");
  assert.equal(sym(snap, "Fs").doc, "");

  const first = sym(snap, "FIRST");
  assert.equal(first.body, "/** First doc. */\nexport const FIRST = 1;");
  assert.equal(first.doc, "First doc.");

  const parsed = parseSymbol(money.body);
  assert.equal(parsed.ok, true);
  assert.equal(parsed.display_name, "money");
  assert.equal(parsed.doc, money.doc);
  assert.deepEqual(parsed.contract, money.contract);

  // Round trip: project every container, re-import the projected files, compare bodies + docs.
  const root2 = scratch("jsdoc-rt");
  const projected: Record<string, string> = { "tsconfig.json": files["tsconfig.json"]! };
  for (const ctr of Object.values(snap.containers)) {
    Object.assign(projected, projectContainer(snap, ctr.container_id).files);
  }
  assert.ok(projected["src/money.ts"]!.includes(" * Integer cents — never floats."), "projection keeps JSDoc");
  writeTree(root2, projected);
  const snap2 = importRepo(root2);
  for (const sv of Object.values(snap.symbols)) {
    const again = sym(snap2, sv.display_name);
    assert.equal(again.body, sv.body, `${sv.display_name} body round-trips`);
    assert.equal(again.doc, sv.doc, `${sv.display_name} doc round-trips`);
    assert.ok(!again.body.includes(banner), `${sv.display_name} never absorbs the banner`);
  }
});

test("tsconfig `paths` resolve from the config that sets them when the TypeScript workspace is a subdirectory of the repo (tsgo)", () => {
  const root = scratch("paths-subdir");
  fs.mkdirSync(path.join(root, ".git"));
  writeTree(root, {
    "frontend/tsconfig.base.json": `{
  "compilerOptions": {
    "strict": true,
    "module": "esnext",
    "moduleResolution": "bundler",
    "noEmit": true,
    "paths": { "test-shim": ["./tools/test-shim.d.ts"] }
  }
}
`,
    "frontend/tools/test-shim.d.ts": "export declare const shimmed: number;\n",
    "frontend/libs/a/tsconfig.json": `{ "extends": "../../tsconfig.base.json", "include": ["src"] }\n`,
    "frontend/libs/a/src/use.ts": `import { shimmed } from "test-shim";\n\nexport function doubled(): number {\n  return shimmed * 2;\n}\n`,
  });
  const snap = importRepo(root);
  const doubled = sym(snap, "doubled");
  assert.deepEqual(validateScopedTsgo(snap, [doubled.symbol_id]), []);
  // A real type error through the alias still fails, so the alias is resolved rather than ignored.
  const broken: Snapshot = {
    ...snap,
    symbols: { ...snap.symbols, [doubled.symbol_id]: { ...doubled, body: doubled.body.replace("shimmed * 2", "shimmed.toUpperCase()") } },
  };
  const msgs = validateScopedTsgo(broken, [doubled.symbol_id]).map((d) => d.message);
  assert.ok(msgs.some((m) => m.includes("toUpperCase")), JSON.stringify(msgs));
});

test("SACE_ADAPTER_ROOT (sace.toml [[adapters]] root) picks the subdirectory workspace over an unrelated tsconfig at the repo root (tsgo)", () => {
  // Walk-up discovery stops at the repo root's own tsconfig (here one for scripts), so the frontend's
  // `paths` alias is never seen; the configured root names the workspace instead.
  const root = scratch("layout-root");
  fs.mkdirSync(path.join(root, ".git"));
  writeTree(root, {
    "tsconfig.json": `{ "compilerOptions": { "strict": true, "noEmit": true }, "include": ["scripts"] }\n`,
    "scripts/tool.ts": "export const tool = 1;\n",
    "frontend/tsconfig.base.json": `{
  "compilerOptions": {
    "strict": true,
    "module": "esnext",
    "moduleResolution": "bundler",
    "noEmit": true,
    "paths": { "test-shim": ["./tools/test-shim.d.ts"] }
  }
}
`,
    "frontend/tools/test-shim.d.ts": "export declare const shimmed: number;\n",
    "frontend/libs/a/tsconfig.json": `{ "extends": "../../tsconfig.base.json", "include": ["src"] }\n`,
    "frontend/libs/a/src/use.ts": `import { shimmed } from "test-shim";\n\nexport function doubled(): number {\n  return shimmed * 2;\n}\n`,
  });
  const snap = importRepo(root);
  const doubled = sym(snap, "doubled");
  const guessed = validateScopedTsgo(snap, [doubled.symbol_id]).map((d) => d.message);
  assert.ok(guessed.some((m) => m.includes("test-shim")), `walk-up must miss the alias: ${JSON.stringify(guessed)}`);
  process.env["SACE_ADAPTER_ROOT"] = path.join(root, "frontend");
  try {
    assert.deepEqual(validateScopedTsgo(snap, [doubled.symbol_id]).map((d) => d.message), []);
  } finally {
    delete process.env["SACE_ADAPTER_ROOT"];
  }
});

test("SACE_ADAPTER_ROOT also scopes static import edges: aliases come from the configured workspace's tsconfig", () => {
  const root = scratch("layout-edges");
  fs.mkdirSync(path.join(root, ".git"));
  writeTree(root, {
    "tsconfig.json": `{ "compilerOptions": { "strict": true }, "include": ["scripts"] }\n`,
    "frontend/tsconfig.base.json": `{ "compilerOptions": { "moduleResolution": "bundler", "paths": { "@ui/*": ["./libs/ui/src/*"] } } }\n`,
    "frontend/libs/ui/src/button.ts": "export function button(): string {\n  return \"b\";\n}\n",
    "frontend/libs/a/src/use.ts": `import { button } from "@ui/button";\n\nexport function useButton(): string {\n  return button();\n}\n`,
  });
  const edgeToButton = (snap: Snapshot): boolean =>
    sym(snap, "useButton").refs.some((e: DependencyEdge) => e.to === sym(snap, "button").symbol_id);
  assert.equal(edgeToButton(importRepo(root)), false, "walk-up from the repo root never sees the frontend alias");
  process.env["SACE_ADAPTER_ROOT"] = path.join(root, "frontend");
  try {
    assert.equal(edgeToButton(importRepo(root)), true);
  } finally {
    delete process.env["SACE_ADAPTER_ROOT"];
  }
});

test("SACE_ADAPTER_ROOT without its own node_modules uses the install hoisted to the repo root (tsgo)", () => {
  // pnpm / yarn / npm / bun workspaces install once at the repo root, not in the workspace directory.
  const root = scratch("layout-hoisted");
  fs.mkdirSync(path.join(root, ".git"));
  writeTree(root, {
    "node_modules/fake-lib/package.json": `{ "name": "fake-lib", "main": "index.js" }\n`,
    "node_modules/fake-lib/index.js": "exports.shout = (s) => s.toUpperCase();\n",
    "node_modules/@types/fake-lib/package.json": `{ "name": "@types/fake-lib", "types": "index.d.ts" }\n`,
    "node_modules/@types/fake-lib/index.d.ts": "export declare function shout(s: string): string;\n",
    "frontend/tsconfig.base.json": `{
  "compilerOptions": { "strict": true, "module": "esnext", "moduleResolution": "bundler", "noEmit": true }
}
`,
    "frontend/libs/b/tsconfig.json": `{ "extends": "../../tsconfig.base.json", "include": ["src"] }\n`,
    "frontend/libs/b/src/use.ts": `import { shout } from "fake-lib";\n\nexport function loud(): string {\n  return shout("hi");\n}\n`,
  });
  const snap = importRepo(root);
  const loud = sym(snap, "loud");
  process.env["SACE_ADAPTER_ROOT"] = path.join(root, "frontend");
  try {
    assert.deepEqual(validateScopedTsgo(snap, [loud.symbol_id]).map((d) => d.message), []);
    const broken: Snapshot = {
      ...snap,
      symbols: { ...snap.symbols, [loud.symbol_id]: { ...loud, body: loud.body.replace('shout("hi")', "shout(42)") } },
    };
    const msgs = validateScopedTsgo(broken, [loud.symbol_id]).map((d) => d.message);
    assert.ok(msgs.some((m) => m.includes("TS2345")), JSON.stringify(msgs));
  } finally {
    delete process.env["SACE_ADAPTER_ROOT"];
  }
});

test("a package with its own node_modules still resolves hoisted @types from the workspace install (tsgo)", () => {
  // bun / pnpm layout: the workspace install holds the package and its hoisted `@types`; each workspace
  // package gets a small `node_modules` with only its direct deps (here the JS-only package itself).
  const root = scratch("pkg-node-modules");
  fs.mkdirSync(path.join(root, ".git"));
  const jsOnly = { "package.json": `{ "name": "fake-lib", "main": "index.js" }\n`, "index.js": "exports.shout = (s) => s.toUpperCase();\n" };
  const files: Record<string, string> = {
    "frontend/package.json": `{ "name": "workspace", "private": true }\n`,
    "frontend/tsconfig.base.json": `{
  "compilerOptions": { "strict": true, "module": "esnext", "moduleResolution": "bundler", "noEmit": true }
}
`,
    "frontend/node_modules/@types/fake-lib/package.json": `{ "name": "@types/fake-lib", "types": "index.d.ts" }\n`,
    "frontend/node_modules/@types/fake-lib/index.d.ts": "export declare function shout(s: string): string;\n",
    "frontend/libs/b/package.json": `{ "name": "b", "dependencies": { "fake-lib": "1.0.0" } }\n`,
    "frontend/libs/b/tsconfig.json": `{ "extends": "../../tsconfig.base.json", "include": ["src"] }\n`,
    "frontend/libs/b/src/use.ts": `import { shout } from "fake-lib";\n\nexport function loud(): string {\n  return shout("hi");\n}\n`,
  };
  for (const [rel, text] of Object.entries(jsOnly)) {
    files[`frontend/node_modules/fake-lib/${rel}`] = text;
    files[`frontend/libs/b/node_modules/fake-lib/${rel}`] = text;
  }
  writeTree(root, files);
  const snap = importRepo(root);
  const loud = sym(snap, "loud");
  assert.deepEqual(validateScopedTsgo(snap, [loud.symbol_id]).map((d) => d.message), []);
  // The types really are in use: a wrong argument type through the import still fails.
  const broken: Snapshot = {
    ...snap,
    symbols: { ...snap.symbols, [loud.symbol_id]: { ...loud, body: loud.body.replace('shout("hi")', "shout(42)") } },
  };
  const msgs = validateScopedTsgo(broken, [loud.symbol_id]).map((d) => d.message);
  assert.ok(msgs.some((m) => m.includes("TS2345")), JSON.stringify(msgs));
});

test("pre-existing TS2307 of an unbuilt external module is baselined; new imports and type errors still fail (tsc and tsgo)", () => {
  const root = scratch("unbuilt");
  writeTree(root, {
    "tsconfig.json": `{
  "compilerOptions": {
    "strict": true,
    "module": "esnext",
    "moduleResolution": "bundler",
    "noEmit": true,
    "paths": { "@app/*": ["./src/*"] }
  },
  "include": ["src"]
}
`,
    "src/util.ts": "export function helper(n: number): number {\n  return n + 1;\n}\n",
    "src/app.ts": `import { initSignals } from "unbuilt-wasm-pkg";
import * as util from "@app/util";

export function run(): number {
  initSignals();
  return util.helper(1);
}
`,
    "src/rel.ts": `import { gone } from "./missing-local";

export function rel(): number {
  return gone;
}
`,
  });
  const snap = importRepo(root);
  const run = sym(snap, "run");
  const app = ctrByPath(snap, "src/app.ts")!;
  const baseImports = app.external_imports ?? [];
  assert.ok(baseImports.includes(`import { initSignals } from "unbuilt-wasm-pkg";`), JSON.stringify(baseImports));
  assert.ok(baseImports.includes(`import * as util from "@app/util";`), JSON.stringify(baseImports));

  const withBody = (s: SymbolVersion, body: string, base: Snapshot = snap): Snapshot => ({
    ...base,
    symbols: { ...base.symbols, [s.symbol_id]: { ...s, body } },
  });
  const withAppImports = (lines: string[]): Snapshot => ({
    ...snap,
    containers: { ...snap.containers, [app.container_id]: { ...app, external_imports: lines } },
  });
  const engines = (overlay: Snapshot, ids: string[]) => ({
    tsc: validateScoped(overlay, ids).map((d) => d.message),
    tsgo: validateScopedTsgo(overlay, ids).map((d) => d.message),
  });
  const mentions = (msgs: string[], text: string) => msgs.filter((m) => m.includes(text)).length;

  // 1. A comment / body edit of a file whose pre-existing external import fails on disk too: clean.
  const commentEdit = withBody(run, run.body.replace("initSignals();", "initSignals(); // harmless note"));
  for (const [engine, msgs] of Object.entries(engines(commentEdit, [run.symbol_id]))) {
    assert.deepEqual(msgs, [], `${engine}: harmless edit must pass`);
  }

  // 2. A NEW broken import is rejected (and the baselined one stays quiet).
  for (const [engine, msgs] of Object.entries(
    engines(withAppImports([...baseImports, `import { y } from "brand-new-missing";`]), [run.symbol_id]),
  )) {
    assert.equal(mentions(msgs, "brand-new-missing"), 1, `${engine}: ${JSON.stringify(msgs)}`);
    assert.equal(mentions(msgs, "unbuilt-wasm-pkg"), 0, `${engine}: ${JSON.stringify(msgs)}`);
  }

  // 3. A second, new import from the SAME missing package is a new statement: rejected.
  for (const [engine, msgs] of Object.entries(
    engines(withAppImports([...baseImports, `import { other } from "unbuilt-wasm-pkg";`]), [run.symbol_id]),
  )) {
    assert.equal(mentions(msgs, "unbuilt-wasm-pkg"), 1, `${engine}: ${JSON.stringify(msgs)}`);
  }

  // 4. An EDITED pre-existing import line is new text: rejected.
  const edited = baseImports.map((l) =>
    l.includes("unbuilt-wasm-pkg") ? `import { initSignals, extra } from "unbuilt-wasm-pkg";` : l,
  );
  for (const [engine, msgs] of Object.entries(engines(withAppImports(edited), [run.symbol_id]))) {
    assert.equal(mentions(msgs, "unbuilt-wasm-pkg"), 1, `${engine}: ${JSON.stringify(msgs)}`);
  }

  // 5. Any type error in that same file is still rejected.
  const typeError = withBody(run, run.body.replace("initSignals();", `initSignals();\n  const n: number = "bad";`));
  for (const [engine, msgs] of Object.entries(engines(typeError, [run.symbol_id]))) {
    assert.equal(mentions(msgs, "not assignable to type 'number'"), 1, `${engine}: ${JSON.stringify(msgs)}`);
  }

  // 6. A relative import that is missing on disk too is NEVER baselined.
  const relSym = sym(snap, "rel");
  const relEdit = withBody(relSym, relSym.body.replace("return gone;", "return gone; // note"));
  for (const [engine, msgs] of Object.entries(engines(relEdit, [relSym.symbol_id]))) {
    assert.equal(mentions(msgs, "./missing-local"), 1, `${engine}: ${JSON.stringify(msgs)}`);
  }

  // 7. An unchanged `paths` alias import whose target is deleted in the overlay resolves on disk,
  //    so it has no baseline: rejected (a pattern match on "pre-existing import line" would pass it).
  const utilCtr = ctrByPath(snap, "src/util.ts")!;
  const containers = { ...snap.containers };
  delete containers[utilCtr.container_id];
  const symbols = Object.fromEntries(
    Object.entries(snap.symbols).filter(([, sv]) => sv.container_id !== utilCtr.container_id),
  );
  const deleted = withBody(run, run.body.replace("initSignals();", "initSignals(); // note"), {
    ...snap,
    containers,
    symbols,
  });
  const tscDeleted = validateScoped(deleted, [run.symbol_id]).map((d) => d.message);
  assert.equal(mentions(tscDeleted, "@app/util"), 1, `tsc: ${JSON.stringify(tscDeleted)}`);
  assert.equal(mentions(tscDeleted, "unbuilt-wasm-pkg"), 0, `tsc: ${JSON.stringify(tscDeleted)}`);
});

test("tsconfig `paths` and package.json `exports` edited on disk apply on the next call without a restart; unchanged configs stay cached (tsc and tsgo)", () => {
  const root = scratch("cfg-refresh");
  const tsconfig = (paths: Record<string, string[]>): string =>
    `${JSON.stringify({ compilerOptions: { strict: true, module: "esnext", moduleResolution: "bundler", noEmit: true, paths }, include: ["src", "lib", "lib2", "packages"] }, null, 2)}\n`;
  const pkgJson = (entry: string): string => `${JSON.stringify({ name: "@acme/pkg", exports: { ".": entry } })}\n`;
  writeTree(root, {
    "tsconfig.json": tsconfig({ "@lib/*": ["./lib/*"] }),
    "lib/num.ts": "export function value(): number {\n  return 1;\n}\n",
    "lib2/num.ts": `export function value(): string {\n  return "two";\n}\n`,
    "src/main.ts": `import { value } from "@alt/num";\n\nexport function useValue(): number {\n  return value();\n}\n`,
    "packages/acme/package.json": pkgJson("./src/one.ts"),
    "packages/acme/src/one.ts": "export function pick(): number {\n  return 1;\n}\n",
    "packages/acme/src/two.ts": `export function pick(): string {\n  return "2";\n}\n`,
    "src/pkg.ts": `import { pick } from "@acme/pkg";\n\nexport function usePick(): number {\n  return pick();\n}\n`,
  });
  const snap = importRepo(root);
  const idIn = (name: string, rel: string): string => {
    const ctr = ctrByPath(snap, rel)!;
    const hit = Object.values(snap.symbols).find((s) => s.display_name === name && s.container_id === ctr.container_id);
    assert.ok(hit, `${name} in ${rel}`);
    return hit.symbol_id;
  };
  const useValue = sym(snap, "useValue").symbol_id;
  const usePick = sym(snap, "usePick").symbol_id;
  const notAssignable = (msgs: string[]): number => msgs.filter((m) => m.includes("Type 'string' is not assignable to type 'number'")).length;
  const tsc = (sid: string): string[] => validateScoped(snap, [sid]).map((d) => d.message);
  const tsgo = (sid: string): string[] => validateScopedTsgo(snap, [sid]).map((d) => d.message);
  const callees = (sid: string): string[] => analyzeSymbol(snap, sid).refs.map((e) => e.to);

  // Before: `@alt/*` is no alias (value() is untyped) and `@acme/pkg` exports one.ts (a number).
  assert.equal(notAssignable(tsc(useValue)), 0);
  assert.equal(notAssignable(tsgo(useValue)), 0, "warm tsgo session before the edit");
  assert.equal(notAssignable(tsc(usePick)), 0);
  assert.ok(callees(usePick).includes(idIn("pick", "packages/acme/src/one.ts")), JSON.stringify(callees(usePick)));
  assert.ok(!callees(useValue).includes(idIn("value", "lib2/num.ts")));

  // Unchanged configs: the same cached workspace config, nothing to refresh.
  const cached = getWorkspaceConfig(root);
  assert.equal(refreshWorkspaceConfigIfChanged(root), false);
  assert.equal(refreshRepoConfigIfChanged(root), false);
  assert.equal(notAssignable(tsc(useValue)), 0);
  assert.strictEqual(getWorkspaceConfig(root), cached, "unchanged configs stay cached");
  assert.ok(cached.watch.files().includes(fs.realpathSync(path.join(root, "tsconfig.json"))), JSON.stringify(cached.watch.files()));

  // Edit both configs on disk; the very next call of each engine sees them (same process, no restart).
  writeTree(root, {
    "tsconfig.json": tsconfig({ "@lib/*": ["./lib/*"], "@alt/*": ["./lib2/*"] }),
    "packages/acme/package.json": pkgJson("./src/two.ts"),
  });
  assert.equal(notAssignable(tsc(useValue)), 1, "tsc: new `paths` alias resolves to lib2 (a string)");
  assert.notStrictEqual(getWorkspaceConfig(root), cached, "config rebuilt");
  assert.equal(notAssignable(tsgo(useValue)), 1, "warm tsgo session picks up the new `paths` alias");
  assert.ok(callees(useValue).includes(idIn("value", "lib2/num.ts")), JSON.stringify(callees(useValue)));
  assert.equal(notAssignable(tsc(usePick)), 1, "tsc: workspace `exports` now point at two.ts");
  assert.ok(callees(usePick).includes(idIn("pick", "packages/acme/src/two.ts")), JSON.stringify(callees(usePick)));

  // And it is stable again afterwards.
  const rebuilt = getWorkspaceConfig(root);
  assert.equal(refreshRepoConfigIfChanged(root), false);
  assert.strictEqual(getWorkspaceConfig(root), rebuilt);
});


test("verbatim Windows repo roots resolve to plain paths", () => {
  assert.equal(resolveRepoRoot(String.raw`\\?\C:\work\repo`, "win32"), String.raw`C:\work\repo`);
  assert.equal(resolveRepoRoot(String.raw`\\?\UNC\srv\share\repo`, "win32"), String.raw`\\srv\share\repo`);
  assert.equal(resolveRepoRoot(String.raw`D:\repo`, "win32"), String.raw`D:\repo`);
  assert.equal(resolveRepoRoot("/work/repo", "linux"), "/work/repo");
});

test(
  "a verbatim repo_root imports and validates with tsgo on Windows",
  { skip: process.platform === "win32" ? false : "verbatim paths exist only on Windows" },
  () => {
    const root = fs.realpathSync(scratch("verbatim-root"));
    writeTree(root, {
      "tsconfig.json": `{ "compilerOptions": { "strict": true, "module": "nodenext", "target": "es2022" }, "include": ["src"] }\n`,
      "src/math.ts": "export function add(a: number, b: number): number {\n  return a + b;\n}\n",
      "src/main.ts": `import { add } from "./math.js";\n\nexport function two(): number {\n  return add(1, 1);\n}\n`,
    });
    // What `fs::canonicalize` (and so `sace-server repo register --root`) hands the adapter.
    const snap = importRepo("\\\\?\\" + root);
    assert.deepEqual(validateScopedTsgo(snap, [sym(snap, "two").symbol_id]), []);
  },
);

test("the tsgo CLI fallback command really runs on this platform", () => {
  const bin = path.resolve(HERE, "../../node_modules/.bin/tsgo");
  const [file, args] = tsgoInvocation(bin, ["--version"]);
  assert.match(execFileSync(file, args, { encoding: "utf8" }), /Version/);
  assert.deepEqual(tsgoInvocation("/x/node_modules/.bin/tsgo", ["-p", "t"], "linux"), ["/x/node_modules/.bin/tsgo", ["-p", "t"]]);
});
