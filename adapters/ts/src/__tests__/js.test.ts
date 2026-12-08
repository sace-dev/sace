import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { execFileSync } from "node:child_process";
import { renameSymbolBody } from "../rename.js";
import { analyzeSymbol, importFiles, importRepo, parseSymbol, projectContainer, validateScoped, validateScopedTsgo } from "../ts_engine.js";
import type { Diagnostic, Snapshot, SymbolVersion } from "../protocol.js";

// Plain JavaScript (`.js` / `.jsx` / `.mjs` / `.cjs`) as first-class containers (issue #20).

const jsScratchDirs: string[] = [];

process.on("exit", () => {
  for (const d of jsScratchDirs) fs.rmSync(d, { recursive: true, force: true });
});

function jsScratch(name: string): string {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), `sace-ts-js-test-${name}-`)));
  jsScratchDirs.push(dir);
  return dir;
}

function writeJsTree(root: string, files: Record<string, string>): void {
  for (const [rel, text] of Object.entries(files)) {
    const p = path.join(root, rel);
    fs.mkdirSync(path.dirname(p), { recursive: true });
    fs.writeFileSync(p, text, "utf8");
  }
}

function withJsEnv<T>(vars: Record<string, string | undefined>, fn: () => T): T {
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

function named(snap: Snapshot, name: string, sourcePath?: string): SymbolVersion {
  const containerId = sourcePath === undefined ? undefined : ctrAt(snap, sourcePath).container_id;
  const hits = Object.values(snap.symbols).filter(
    (s) => s.display_name === name && (containerId === undefined || s.container_id === containerId),
  );
  assert.equal(hits.length, 1, `expected one symbol named ${name} in ${sourcePath ?? "the snapshot"}, got ${hits.length}`);
  return hits[0]!;
}

function ctrAt(snap: Snapshot, rel: string) {
  const c = Object.values(snap.containers).find((x) => x.path_meta === rel);
  assert.ok(c, `container ${rel} missing`);
  return c;
}

/** `Kind:display_name` of every outgoing edge (targets outside the snapshot keep their id). */
function refNames(snap: Snapshot, sv: SymbolVersion): string[] {
  return sv.refs.map((e) => `${e.kind}:${snap.symbols[e.to]?.display_name ?? e.to}`).sort();
}

/** Import every streaming / full-checker mode the same way. */
function importJsRepo(root: string, streaming: boolean): Snapshot {
  return withJsEnv({ SACE_TS_STREAMING_THRESHOLD: streaming ? "0" : undefined, SACE_RESPECT_GITIGNORE: "0" }, () =>
    importRepo(root),
  );
}

/** A copy of `snap` with `name`'s body replaced: the edited snapshot and the edited symbol id. */
function withBody(snap: Snapshot, name: string, body: string): [Snapshot, string] {
  const copy = structuredClone(snap);
  const target = Object.values(copy.symbols).find((s) => s.display_name === name);
  assert.ok(target, `symbol ${name} missing`);
  target.body = body;
  return [copy, target.symbol_id];
}

function stripBanner(text: string): string {
  return text
    .split("\n")
    .filter((l) => !l.includes(["GENERATED", "BY", "SACE"].join(" ")))
    .join("\n");
}

const JS_REPO: Record<string, string> = {
  // CommonJS with a shebang, a `@ts-check` pragma, a directive and leading `require` imports.
  "src/math.cjs": `#!/usr/bin/env node
// @ts-check
'use strict';
const path = require('node:path');
const { helper } = require('./helper.js');

/**
 * Adds two numbers.
 * @param {number} a
 * @param {number} b
 * @returns {number}
 */
function add(a, b) {
  return helper(a) + b;
}

exports.sub = function (a, b) {
  return a - b;
};

module.exports.add = add;

exports.base = path.sep;
`,
  // CommonJS `.js`: semicolon-free style, a JSDoc typedef, an object-literal `module.exports`.
  "src/helper.js": `/** @typedef {{ id: number, name: string }} User */

/**
 * @param {number} x
 * @returns {number}
 */
function helper(x) { return x * 2 }

const VERSION = '1.0'

module.exports = { helper, VERSION, greet(name) { return \`hi \${name}\` } }
`,
  // ESM JavaScript importing a TypeScript module.
  "src/esm.mjs": `import { readFileSync } from 'node:fs'
import { formatName } from './format.js'

export function shout(name) {
  return formatName(name).toUpperCase()
}

export const read = (p) => readFileSync(p, 'utf8')
`,
  // TypeScript importing CommonJS JavaScript and a default-exported JSX component.
  "src/format.ts": `import { helper } from "./helper.js";
import Button from "./Button.jsx";

export function formatName(n: string): string {
  return n.trim() + String(helper(1));
}

export const buttonComponent = Button;
`,
  "src/App.jsx": `import { formatName } from './format.js'
import Button, { Small } from './Button.jsx'

/** Root component. */
export default function App({ user }) {
  return (
    <div className="app">
      <Button label={formatName(user.name)} />
      <Small label="x" />
    </div>
  )
}
`,
  "src/Button.jsx": `export default function Button({ label }) {
  return <button type="button">{label}</button>
}

export const Small = (props) => <Button {...props} />
`,
  "src/legacy.js": `var counter = 0, step = 2

function tick() {
  counter += step
  return counter
}
`,
  // Untracked package files are pruned; ambiguous directories remain importable.
  "dist/bundle.js": "export const shouldNotImport = 1;\n",
  "build/out.js": "export const alsoNot = 1;\n",
  "node_modules/dep/index.js": "module.exports = 1;\n",
  ".next/server.js": "module.exports = 2;\n",
};

const JS_PATHS = [
  ".next/server.js",
  "build/out.js",
  "dist/bundle.js",
  "src/App.jsx",
  "src/Button.jsx",
  "src/esm.mjs",
  "src/format.ts",
  "src/helper.js",
  "src/legacy.js",
  "src/math.cjs",
];

function checkJsSnapshot(snap: Snapshot, mode: string): void {
  assert.deepEqual(
    Object.values(snap.containers).map((c) => c.path_meta).sort(),
    JS_PATHS,
    `${mode}: JS/JSX/MJS/CJS sources imported from source and ambiguous directories`,
  );
  for (const c of Object.values(snap.containers)) assert.equal(c.language, "typescript", `${mode}: ${c.path_meta} language`);

  // CommonJS: header + directive + verbatim `require` lines, dependency order from `require`.
  const math = ctrAt(snap, "src/math.cjs");
  assert.deepEqual(math.external_imports, [
    "#!/usr/bin/env node\n// @ts-check",
    "'use strict';",
    "const path = require('node:path');",
    "const { helper } = require('./helper.js');",
  ]);
  assert.deepEqual(
    math.dep_order.map((d) => snap.containers[d.container_id]?.path_meta),
    ["src/helper.js"],
    `${mode}: require() targets join dep_order`,
  );
  assert.deepEqual(
    math.members.map((id) => `${snap.symbols[id]!.kind}:${snap.symbols[id]!.display_name}`),
    ["function:add", "cjs_export:exports.sub", "cjs_export:module.exports.add", "cjs_export:exports.base"],
  );
  assert.deepEqual(refNames(snap, named(snap, "add")), ["Calls:helper"], `${mode}: CJS require -> CJS export`);
  assert.deepEqual(refNames(snap, named(snap, "module.exports.add")), ["References:add"]);
  assert.deepEqual(
    refNames(snap, named(snap, "module.exports", "src/helper.js")),
    ["References:VERSION", "References:helper"],
    `${mode}: module.exports = { helper, VERSION }`,
  );
  assert.match(named(snap, "module.exports", ".next/server.js").body, /module\.exports = 2/);

  // ESM JavaScript keeps its import lines verbatim (quotes, no semicolons) and links to TypeScript.
  assert.deepEqual(ctrAt(snap, "src/esm.mjs").external_imports, [
    "import { readFileSync } from 'node:fs'",
    "import { formatName } from './format.js'",
  ]);
  assert.deepEqual(refNames(snap, named(snap, "shout")), ["Calls:formatName"], `${mode}: JS -> TS`);
  // TypeScript -> CommonJS JavaScript and TypeScript -> JSX default export.
  assert.deepEqual(refNames(snap, named(snap, "formatName")), ["Calls:helper"], `${mode}: TS -> JS`);
  assert.deepEqual(refNames(snap, named(snap, "buttonComponent")), ["References:Button"], `${mode}: TS -> JSX`);
  // React components: JSX tags reference the imported components.
  assert.deepEqual(
    refNames(snap, named(snap, "App")),
    ["Calls:formatName", "References:Button", "References:Small"],
    `${mode}: JSX -> JSX / TS`,
  );
  assert.deepEqual(refNames(snap, named(snap, "Small")), ["References:Button"]);
  assert.deepEqual(refNames(snap, named(snap, "tick")), ["References:counter", "References:step"]);

  // Contracts: export shape, JSDoc types, typedefs, CommonJS exports.
  assert.equal(named(snap, "add").contract.surface, "function add: (a: number, b: number) => number");
  assert.ok(named(snap, "App").contract.surface.startsWith("export default function App: "), named(snap, "App").contract.surface);
  assert.ok(named(snap, "Small").contract.surface.startsWith("export const Small: "));
  assert.ok(named(snap, "shout").contract.surface.startsWith("export function shout: (name"));
  const helperSurface = named(snap, "helper").contract.surface;
  assert.ok(helperSurface.startsWith("function helper: (x: number) => number"), helperSurface);
  assert.ok(helperSurface.endsWith("@typedef {{ id: number, name: string }} User"), helperSurface);
  assert.ok(named(snap, "exports.sub").contract.surface.startsWith("cjs exports.sub: (a"));
  assert.ok(named(snap, "module.exports", "src/helper.js").contract.surface.startsWith("cjs module.exports: {"));
  assert.equal(named(snap, "exports.sub").visibility, "exported");
  assert.equal(named(snap, "add").visibility, "private");
  assert.equal(named(snap, "App").doc, "Root component.");
  // `var counter = 0, step = 2` still splits per declarator.
  assert.equal(named(snap, "counter").kind, "var");
  assert.equal(named(snap, "step").kind, "var");
}

test("JS / JSX / MJS / CJS import as containers: ESM + CommonJS symbols, contracts and cross-file JS <-> TS refs (full checker and streaming)", () => {
  const root = jsScratch("import");
  writeJsTree(root, JS_REPO);
  checkJsSnapshot(importJsRepo(root, false), "full");
  checkJsSnapshot(importJsRepo(root, true), "streaming");
});

test("JS contracts without a checker use JSDoc @param / @returns types", () => {
  const root = jsScratch("syntactic");
  writeJsTree(root, JS_REPO);
  const snap = importJsRepo(root, true);
  assert.equal(named(snap, "add").contract.surface, "function add: (a: number, b: number) => number");
  assert.equal(named(snap, "shout").contract.surface, "export function shout: (name) => unknown");
  assert.equal(named(snap, "read").contract.surface, "export const read: (p) => unknown");
  assert.equal(named(snap, "exports.sub").contract.surface, "cjs exports.sub: (a, b) => unknown");
  assert.equal(named(snap, "module.exports.add").contract.surface, "cjs module.exports.add: typeof add");
  assert.equal(named(snap, "module.exports", "src/helper.js").contract.surface, "cjs module.exports: { helper, VERSION, greet }");
});

test("JS projection preserves header, directives, require / import lines, JSX and JSDoc, and re-imports identically", () => {
  const root = jsScratch("roundtrip");
  writeJsTree(root, JS_REPO);
  for (const streaming of [false, true]) {
    const snap = importJsRepo(root, streaming);
    const projected: Record<string, string> = {};
    for (const c of Object.values(snap.containers)) {
      projected[c.path_meta] = projectContainer(snap, c.container_id).files[c.path_meta]!;
    }

    const math = projected["src/math.cjs"]!;
    assert.ok(math.startsWith("#!/usr/bin/env node\n// @ts-check\n'use strict';\n"), math);
    assert.ok(stripBanner(math).includes("const path = require('node:path');\nconst { helper } = require('./helper.js');\n"));
    // Untouched statements stay verbatim: semicolon-free statements, JSX, quotes, JSDoc.
    for (const rel of JS_PATHS) {
      const original = JS_REPO[rel]!;
      for (const stmt of original.split("\n\n").slice(1)) {
        assert.ok(projected[rel]!.includes(stmt.trim()), `${rel}: projection lost ${JSON.stringify(stmt)}`);
      }
    }
    assert.ok(projected["src/helper.js"]!.includes("const VERSION = '1.0'\n"), "no semicolon added");
    assert.ok(projected["src/Button.jsx"]!.includes("export const Small = (props) => <Button {...props} />\n"));
    // A default import of a JSX component is never re-derived as a named import.
    assert.equal(
      stripBanner(projected["src/format.ts"]!).split("\n").filter((l) => l.startsWith("import ")).join("\n"),
      'import { helper } from "./helper.js";\nimport Button from "./Button.jsx";',
    );
    assert.equal(
      stripBanner(projected["src/App.jsx"]!).split("\n").filter((l) => l.startsWith("import ")).join("\n"),
      "import { formatName } from './format.js'\nimport Button, { Small } from './Button.jsx'",
    );

    // import -> project -> re-import is a fixed point (same ids, bodies, docs, contracts, imports).
    const again = jsScratch("roundtrip-again");
    writeJsTree(again, projected);
    const snap2 = importJsRepo(again, streaming);
    assert.deepEqual(Object.keys(snap2.symbols).sort(), Object.keys(snap.symbols).sort());
    for (const [id, sv] of Object.entries(snap.symbols)) {
      const sv2 = snap2.symbols[id]!;
      assert.equal(sv2.body, sv.body, `${sv.display_name} body`);
      assert.equal(sv2.doc, sv.doc, `${sv.display_name} doc`);
      assert.equal(sv2.contract.surface, sv.contract.surface, `${sv.display_name} contract`);
      assert.deepEqual(sv2.refs, sv.refs, `${sv.display_name} refs`);
    }
    for (const [id, c] of Object.entries(snap.containers)) {
      assert.deepEqual(snap2.containers[id]!.external_imports, c.external_imports, `${c.path_meta} imports`);
    }
  }
});

test("a file-leading `@ts-check` pragma above a declaration stays at the top of the file, its doc in the body", () => {
  const root = jsScratch("pragma");
  writeJsTree(root, {
    "lib/a.js": `/* Copyright header */
// @ts-check

/** Doubles. @param {number} n */
export function double(n) {
  return n * 2
}
`,
  });
  const snap = importJsRepo(root, false);
  const c = ctrAt(snap, "lib/a.js");
  assert.deepEqual(c.external_imports, ["/* Copyright header */\n// @ts-check"]);
  assert.equal(named(snap, "double").body, "/** Doubles. @param {number} n */\nexport function double(n) {\n  return n * 2\n}");
  const text = projectContainer(snap, c.container_id).files["lib/a.js"]!;
  assert.ok(text.startsWith("/* Copyright header */\n// @ts-check\n"), text);
});

function errorsOf(diags: Diagnostic[], id: string): string[] {
  return diags.filter((d) => d.symbol_id === id).map((d) => d.message);
}

test("check: JS / JSX syntax errors always fail, type errors only under @ts-check / checkJs, TS callers are checked against JSDoc (tsc and tsgo)", () => {
  const root = jsScratch("check");
  writeJsTree(root, JS_REPO);
  const snap = importJsRepo(root, false);
  const engines: Array<[string, (s: Snapshot, ids: string[]) => Diagnostic[]]> = [
    ["tsc", validateScoped],
    ["tsgo", validateScopedTsgo],
  ];
  for (const [engine, validate] of engines) {
    // Unchanged: clean (the pre-existing missing `node:path` types of the on-disk file are baselined,
    // and implicit-any in `@ts-check` JS follows the repo's own (unset) strictness).
    assert.deepEqual(validate(snap, Object.keys(snap.symbols)), [], `${engine}: unchanged snapshot`);

    let [s, id] = withBody(snap, "exports.sub", "exports.sub = function (a, b) {\n  return a - ;\n};");
    let diags = validate(s, [id]);
    assert.ok(errorsOf(diags, id).some((m) => m.includes("Expression expected")), `${engine}: JS syntax ${JSON.stringify(diags)}`);

    [s, id] = withBody(snap, "Button", "export default function Button({ label }) {\n  return <button>{label}</div>\n}");
    diags = validate(s, [id]);
    assert.ok(errorsOf(diags, id).some((m) => m.includes("closing tag")), `${engine}: JSX syntax ${JSON.stringify(diags)}`);

    [s, id] = withBody(snap, "tick", "function tick() {\n  counter += step\n  return counter +\n}");
    diags = validate(s, [id]);
    assert.ok(errorsOf(diags, id).length > 0, `${engine}: unchecked JS still rejects syntax errors`);

    // No `@ts-check`, no `checkJs`: type errors are not reported.
    [s, id] = withBody(snap, "VERSION", "/** @type {number} */\nconst VERSION = '1.0'");
    assert.deepEqual(validate(s, [id]), [], `${engine}: unchecked JS type error ignored`);

    // `// @ts-check` file: JSDoc types are enforced.
    [s, id] = withBody(
      snap,
      "add",
      "/**\n * @param {number} a\n * @param {number} b\n * @returns {number}\n */\nfunction add(a, b) {\n  return helper('x') + b;\n}",
    );
    diags = validate(s, [id]);
    assert.ok(errorsOf(diags, id).some((m) => m.includes("not assignable to parameter of type 'number'")), `${engine}: ${JSON.stringify(diags)}`);

    // TypeScript calling JavaScript: checked against the JS function's JSDoc signature.
    [s, id] = withBody(snap, "formatName", 'export function formatName(n: string): string {\n  return n.trim() + String(helper("one"));\n}');
    diags = validate(s, [id]);
    assert.ok(errorsOf(diags, id).some((m) => m.includes("not assignable to parameter of type 'number'")), `${engine}: ${JSON.stringify(diags)}`);
  }
});

test("check: `checkJs: true` in tsconfig type-checks every JS file (tsc and tsgo)", () => {
  const root = jsScratch("checkjs");
  writeJsTree(root, {
    "tsconfig.json": JSON.stringify({ compilerOptions: { module: "nodenext", moduleResolution: "nodenext", allowJs: true, checkJs: true, noEmit: true } }),
    "src/util.js": "/** @param {number} n */\nexport function twice(n) {\n  return n * 2\n}\n\nexport const LABEL = 'x'\n",
    "src/main.js": "import { twice } from './util.js'\n\nexport const four = twice(2)\n",
  });
  const snap = importJsRepo(root, false);
  assert.equal(named(snap, "twice").contract.surface, "export function twice: (n: number) => number");
  for (const [engine, validate] of [
    ["tsc", validateScoped],
    ["tsgo", validateScopedTsgo],
  ] as const) {
    assert.deepEqual(validate(snap, Object.keys(snap.symbols)), [], `${engine}: unchanged`);
    const [s, id] = withBody(snap, "four", "export const four = twice('2')");
    const diags = validate(s, [id]);
    assert.ok(errorsOf(diags, id).some((m) => m.includes("not assignable to parameter of type 'number'")), `${engine}: ${JSON.stringify(diags)}`);
  }
});

test("analyze_symbol of JS symbols reproduces the importer's refs and contracts", () => {
  const root = jsScratch("analyze");
  writeJsTree(root, JS_REPO);
  const snap = importJsRepo(root, false);
  for (const name of ["add", "module.exports", "module.exports.add", "shout", "App", "Small", "formatName", "tick"]) {
    const sv = named(snap, name, name === "module.exports" ? "src/helper.js" : undefined);
    const a = analyzeSymbol(snap, sv.symbol_id);
    assert.deepEqual(a.refs, sv.refs, `${name} refs`);
    assert.equal(a.contract.surface, sv.contract.surface, `${name} contract`);
  }
  // A JSX edit that newly calls a CommonJS export is linked through the verbatim import lines.
  const [edited, id] = withBody(
    snap,
    "App",
    "export default function App({ user }) {\n  return <Button label={formatName(user.name)} />\n}",
  );
  assert.deepEqual(refNames(edited, { ...edited.symbols[id]!, refs: analyzeSymbol(edited, id).refs }), [
    "Calls:formatName",
    "References:Button",
  ]);
});

test("import_files picks up .jsx / .mjs / .cjs paths", () => {
  const root = jsScratch("importfiles");
  writeJsTree(root, JS_REPO);
  const snap = withJsEnv({ SACE_RESPECT_GITIGNORE: "0" }, () =>
    importFiles(root, ["src/Button.jsx", "src/math.cjs", "src/esm.mjs", "dist/bundle.js"]),
  );
  assert.deepEqual(
    Object.values(snap.containers).map((c) => c.path_meta).sort(),
    ["dist/bundle.js", "src/Button.jsx", "src/esm.mjs", "src/math.cjs"],
  );
  // Edges into files outside the incremental set use the same ids a full import gives them.
  const full = importJsRepo(root, false);
  assert.deepEqual(named(snap, "add").refs, named(full, "add").refs);
  assert.deepEqual(refNames(full, named(snap, "add")), ["Calls:helper"]);
});

test("parse_symbol accepts JSX bodies and CommonJS export statements; rename works in JSX", () => {
  const jsx = parseSymbol("export default function Button({ label }) {\n  return <b>{label}</b>\n}");
  assert.equal(jsx.ok, true);
  assert.equal(jsx.kind, "function");
  assert.equal(jsx.display_name, "Button");
  const cjs = parseSymbol("exports.sub = function (a, b) {\n  return a - b\n}");
  assert.equal(cjs.ok, true);
  assert.equal(cjs.kind, "cjs_export");
  assert.equal(cjs.display_name, "exports.sub");
  assert.equal(parseSymbol("module.exports = { add }").display_name, "module.exports");
  assert.equal(parseSymbol("export const Small = (props) => <Button {...props} />").display_name, "Small");
  assert.equal(parseSymbol("function broken( {").ok, false);

  const renamed = renameSymbolBody("export const Small = (props) => <Button label={Button.name} {...props} />", "Button", "Btn", false);
  assert.equal(renamed.body, "export const Small = (props) => <Btn label={Btn.name} {...props} />");
});

test("an extensionless (bundler-style) JS import resolves to .js / .jsx / index.js sources", () => {
  const root = jsScratch("extensionless");
  writeJsTree(root, {
    "app/main.js": "import { a } from './a'\nimport { b } from './comp'\nimport c from './lib'\n\nexport const all = [a, b, c]\n",
    "app/a.js": "export const a = 1\n",
    "app/comp.jsx": "export const b = <i />\n",
    "app/lib/index.js": "export default 3\n",
  });
  const snap = importJsRepo(root, false);
  assert.deepEqual(
    ctrAt(snap, "app/main.js").dep_order.map((d) => snap.containers[d.container_id]?.path_meta),
    ["app/a.js", "app/comp.jsx", "app/lib/index.js"],
  );
  assert.deepEqual(refNames(snap, named(snap, "all")), ["References:a", "References:b"]);
});

// ── Dot-directories (issue #70) ─────────────────────────────────────────────────────────────

test("tracked TypeScript and JavaScript under dot-directories are indexed and projected", () => {
  const root = jsScratch("dotdirs");
  writeJsTree(root, {
    "src/version.js": "export function currentVersion() {\n  return '1.0.0'\n}\n",
    ".github/scripts/release.mjs":
      "import { currentVersion } from '../../src/version.js'\n\nexport function release() {\n  return currentVersion()\n}\n",
    ".github/scripts/helper.cjs":
      "'use strict';\n\nconst { currentVersion } = require('../../src/version.js');\n\nfunction tagFor() {\n  return `v${currentVersion()}`;\n}\n\nmodule.exports = { tagFor };\n",
    ".config/tool.ts":
      'import { currentVersion } from "../src/version.js";\n\nexport function toolVersion(): string {\n  return currentVersion();\n}\n',
    "main.ts": 'import { toolVersion } from "./.config/tool.js";\n\nexport function banner(): string {\n  return toolVersion();\n}\n',
    ".gitignore": "ignored/\n",
    "ignored/skip.js": "export const skipped = 1\n",
    ".next/chunk.js": "export const nextChunk = 1\n",
    ".turbo/cache.js": "export const turboCache = 1\n",
    ".cache/entry.js": "export const cacheEntry = 1\n",
    ".svelte-kit/output.js": "export const svelteOut = 1\n",
    ".yarn/releases/yarn.cjs": "module.exports = { yarnRelease: 1 }\n",
    ".vscode/tasks.js": "export const vscodeTask = 1\n",
    ".IDEA/workspace.js": "export const ideaWorkspace = 1\n",
  });
  let gitOk = false;
  try {
    execFileSync("git", ["--version"], { stdio: "ignore" });
    gitOk = true;
  } catch {
    gitOk = false;
  }
  if (gitOk) execFileSync("git", ["init", "-q"], { cwd: root });
  writeJsTree(root, { ".git/hooks/pre-commit.js": "export const gitHook = 1\n" });

  const paths = (snap: Snapshot): string[] => Object.values(snap.containers).map((c) => c.path_meta).sort();
  const tracked = [".IDEA/workspace.js", ".cache/entry.js", ".config/tool.ts", ".github/scripts/helper.cjs", ".github/scripts/release.mjs", ".next/chunk.js", ".svelte-kit/output.js", ".turbo/cache.js", ".vscode/tasks.js", ".yarn/releases/yarn.cjs", "main.ts", "src/version.js"].sort();
  const check = (snap: Snapshot, mode: string, expected: string[], streaming: boolean): void => {
    assert.deepEqual(paths(snap), expected, mode);
    assert.deepEqual(refNames(snap, named(snap, "release")), ["Calls:currentVersion"], mode);
    assert.deepEqual(refNames(snap, named(snap, "tagFor")), ["Calls:currentVersion"], mode);
    assert.deepEqual(refNames(snap, named(snap, "toolVersion")), ["Calls:currentVersion"], mode);
    assert.deepEqual(refNames(snap, named(snap, "banner")), ["Calls:toolVersion"], mode);
    assert.deepEqual(
      ctrAt(snap, ".github/scripts/release.mjs").dep_order.map((d) => snap.containers[d.container_id]?.path_meta),
      ["src/version.js"],
      mode,
    );

    const projected: Record<string, string> = {};
    for (const c of Object.values(snap.containers)) {
      projected[c.path_meta] = projectContainer(snap, c.container_id).files[c.path_meta]!;
    }
    // A derived import of a file in a dot-dir next to the importer keeps its `./` prefix.
    assert.ok(stripBanner(projected["main.ts"]!).includes('import { toolVersion } from "./.config/tool.js";\n'), `${mode}: ${projected["main.ts"]}`);
    assert.ok(stripBanner(projected[".github/scripts/release.mjs"]!).includes("import { currentVersion } from '../../src/version.js'\n"), mode);
    assert.ok(stripBanner(projected[".github/scripts/helper.cjs"]!).includes("const { currentVersion } = require('../../src/version.js');\n"), mode);

    // import -> project -> re-import is a fixed point.
    const again = jsScratch("dotdirs-again");
    writeJsTree(again, projected);
    const snap2 = importJsRepo(again, streaming);
    assert.deepEqual(Object.keys(snap2.symbols).sort(), Object.keys(snap.symbols).sort(), mode);
    for (const [id, sv] of Object.entries(snap.symbols)) {
      assert.equal(snap2.symbols[id]!.body, sv.body, `${mode}: ${sv.display_name} body`);
      assert.deepEqual(snap2.symbols[id]!.refs, sv.refs, `${mode}: ${sv.display_name} refs`);
    }
  };

  // Recursive walk: gitignore is not consulted, so `ignored/skip.js` is imported; `.git/` never is.
  for (const streaming of [false, true]) {
    check(importJsRepo(root, streaming), streaming ? "walk streaming" : "walk full", [...tracked, "ignored/skip.js"].sort(), streaming);
  }
  const incremental = withJsEnv({ SACE_RESPECT_GITIGNORE: "0" }, () =>
    importFiles(root, [".github/scripts/release.mjs", ".github/scripts/helper.cjs", ".next/chunk.js", ".vscode/tasks.js"]),
  );
  assert.deepEqual(paths(incremental), [".github/scripts/helper.cjs", ".github/scripts/release.mjs", ".next/chunk.js", ".vscode/tasks.js"]);

  // `git ls-files`: every file is tracked (even the cache / build dot-dirs) except the gitignored one,
  // which proves the git listing (not the walk fallback) produced the result.
  if (gitOk) {
    execFileSync("git", ["add", "-A", "-f"], { cwd: root });
    execFileSync("git", ["rm", "-r", "-q", "--cached", "ignored"], { cwd: root });
    for (const streaming of [false, true]) {
      const snap = withJsEnv({ SACE_TS_STREAMING_THRESHOLD: streaming ? "0" : undefined, SACE_RESPECT_GITIGNORE: undefined }, () =>
        importRepo(root),
      );
      check(snap, streaming ? "git streaming" : "git full", tracked, streaming);
    }
  }
});

