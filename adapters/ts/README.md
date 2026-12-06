# TypeScript 7 (`tsgo`) Language Adapter (`adapters/ts/`)

Adapter #1 implements the language-agnostic 7-method stdio JSON-RPC `LanguageAdapter` protocol for TypeScript and TSX codebases.

## Features

- **TypeScript 7 native Go compiler (`tsgo`) by default:** Powered by `@typescript/native-preview`, with `SACE_TS_ENGINE=tsc` available for differential cross-checking against TypeScript 5.8.
- **Monorepo-aware validation:** Discovers the repository's `tsconfig.json` / `tsconfig.paths.json` chain and symlinks `node_modules` into a warm scratch overlay (`rootDirs: [".", workspaceRoot]`). Rewrites only dirty containers, evicts stale overlay files, and fails closed on config or global compiler errors.
- **Bounded-RAM streaming import:** Uses full `ts.TypeChecker` on small repos (up to 250 files) and switches automatically to single-file streaming AST extraction on large monorepos (tested up to 61,477 files / 315,757 symbols).
- **External import preservation:** Keeps `node:*`, npm package, `@alias/*`, default, namespace, and aliased imports in `container.external_imports` while SACE derives clean intra-repo imports from `symbol_id` edges.
- **Exact `SymbolMap` diagnostics:** Maps compiler errors back to `symbol_id:line` before returning them to agents.



## Plain JavaScript (`.js` / `.jsx` / `.mjs` / `.cjs`)

JavaScript files are first-class containers next to TypeScript ones (container language `typescript`, so one sidecar sees both and edges cross between them). Discovery applies the same rules: `.gitignore`, VCS / build / cache dot-dirs (`SKIP_DOT_DIRS`: `.git`, `.next`, `.turbo`, ...) and `DEFAULT_EXCLUDED_DIRS` (`node_modules`, `dist`, `build`, ...) are skipped; tracked scripts in other dot-dirs (`.github/scripts/`, `.config/`) are imported.

- **Symbols:** top-level functions, classes, `const` / `let` / `var` bindings and React components (JSX functions or arrows), as in TypeScript. CommonJS exports are symbols too: `exports.x = v` / `module.exports.x = v` is addressable as `exports.x` / `module.exports.x`, and `module.exports = v` as `module.exports` (kind `cjs_export`).
- **Imports:** ESM `import` lines of JavaScript files and the leading CommonJS `require` declarations (`const x = require("m")`, `const { a, b: c } = require("m")`, `require("m").p`) stay verbatim in `external_imports` (quotes, semicolons, `.js` / `.mjs` / `.cjs` specifiers survive) and their targets join `dep_order`. A `require` after other code stays a normal statement.
- **Edges:** uses of `require` bindings and imports from JavaScript modules resolve through the export graph to the CommonJS export or the local declaration it aliases (`module.exports = { helper }` links callers to `helper`). JS -> TS and TS -> JS edges come from the type checker (`allowJs`).
- **Contracts:** the export shape (`export`, `export default` or none), parameter lists with JSDoc `@param` / `@returns` / `@type` types (the checker's inferred types on small repos), `@typedef` / `@callback` tags, and `cjs <target>: <type>` for CommonJS exports.
- **Header:** a shebang and the comments that must stay on top (everything above a leading directive / import, else up to the last `// @ts-check` / `// @ts-nocheck` pragma) are kept as the first `external_imports` line and projected above `"use strict"` and the banner. A single JavaScript declaration keeps its statement verbatim (no `;` is added).
- **Checking:** syntax errors of every JavaScript / JSX file are always reported. Type errors are reported for files with `// @ts-check` or when the repository's tsconfig sets `checkJs`; implicit-`any` errors only when it also enables `noImplicitAny` / `strict`. TypeScript callers are checked against the JSDoc signatures of JavaScript functions. Pre-existing missing modules of `require` lines are baselined like `import` lines.

## Build

```bash
cd adapters/ts
npm install
npm run build
```

## Environment Variables

- `SACE_TS_ENGINE`: `tsgo` (default) or `tsc`.
- `SACE_TSGO_MODE`: `api` (default) keeps one warm `tsgo --api` session (the `@typescript/native-preview/unstable/sync` API) alive across `validate_scoped` calls and falls back to a cold `tsgo --noEmit` run on any session error (after 3 consecutive failures it stays on the CLI); `api-only` disables the fallback (for tests); `cli` always uses `tsgo --noEmit`.
- `SACE_REPO_ROOT`: Source repo root for `tsconfig` and `node_modules` discovery (set automatically by `sace-server`).
- `SACE_EXCLUDE`: Comma-separated extra directory names to skip during `import_repo`.
- `SACE_ADAPTER_ROOT` / `SACE_ADAPTER_PROJECT`: absolute workspace directory and tsconfig, set by `sace-server` from the repo's `sace.toml` `[[adapters]] root` / `project` ([repo facts](../../docs/REPO_CONFIG.md)). When either is set, `compilerOptions` and `paths` come from that project (default: the root's `tsconfig.base.json`, then `tsconfig.json`) instead of walking up from each file.
- `SACE_RESPECT_GITIGNORE`: on by default. Inside a git worktree, `import_repo` lists files with `git ls-files --cached --others --exclude-standard`, so `.gitignore` (root and nested), `.git/info/exclude` and global excludes apply. `0` / `false` switch back to the recursive walk. Both modes always skip VCS / build / cache / editor / tool-state dot-dirs (`.git`, `.next`, `.turbo`, `.cache`, `.svelte-kit`, `.yarn`, `.vscode`, ...; see `SKIP_DOT_DIRS`, matched case-insensitively), dependency / build / coverage / test-output dirs (`node_modules`, `dist`, `build`, `out`, `target`, `coverage`, `playwright-report`, `test-results`, `cdk.out`, `__pycache__`, ...; see `DEFAULT_EXCLUDED_DIRS`) and `SACE_EXCLUDE`. Generic names that often hold business code, such as `reports/`, are never skipped by default, and neither are other dot-dirs: tracked tooling in `.github/scripts/`, `.scripts/` or `.config/` is imported.
- `SACE_TS_STREAMING_THRESHOLD`: repos with more TS files than this (default 250) use the streaming importer.

## Module Resolution

The full-checker importer, the streaming importer and `analyze_symbol` share one resolver (`src/workspace.ts`):

- Relative specifiers, with or without `.js` / `.mjs` / `.cjs`, and directory `index` files.
- `tsconfig` `paths` / `baseUrl`, read through `extends` chains of up to 8 levels. Comments and trailing commas are accepted. Exact patterns win, then the longest wildcard prefix.
- Workspace packages: every `package.json` found next to the imported sources maps its `name` to its `exports`, `types` or `main` entry. A `dist/*.js` entry is mapped back to its `src/*.ts` source.
- Barrels: `export *`, `export * as ns`, `export { a as b } from` and `import` + `export { a }`, followed through any number of hops and safe against cycles. A caller that imports through a barrel gets an edge to the canonical declaration.
- A relative or workspace import that resolves to nothing becomes an `Unresolved` edge `"<specifier>#<name>"`. npm packages, `node:` builtins and non-source files that exist on disk (`.json`, `.d.ts`, assets) are never reported as unresolved. JavaScript sources (`.js` / `.jsx` / `.mjs` / `.cjs`, extensionless or `index.js`) resolve like TypeScript ones; a TypeScript source of the same base name wins.
- Every resolved import target and re-export target is listed in `dep_order`, so dependency-closure slices always contain the barrels. Projection emits nothing for entries that have no runtime names.

Projection keeps `external_imports` verbatim and in their stored order. Derived intra-repo imports follow the repository's specifier style. The container's own relative imports decide first. Otherwise the style comes from `moduleResolution` (`nodenext` / `node16` means `.js`) and the relative imports in the first 200 source files. Extensionless repositories get `./products`, not `./products.js`. Relative imports spelled with an explicit TypeScript extension (`./assets.ts`, `.tsx`, `.mts`, `.cts`: Node type stripping, `allowImportingTsExtensions`, `rewriteRelativeImportExtensions`) are always kept verbatim, and a container whose own imports mostly use them derives new imports with the target's source extension too. Derived imports are still regenerated from `refs` (one line per target module, names sorted), not replayed from the original text.

Top-level call statements whose first argument is a string literal get readable names, such as `describe("loader pairing")` or `it.only("x")`. A repeat in the same file gets a ` #2` suffix. Their `symbol_id` is unchanged.

## Extra Methods

- `rename_symbol_body` `{ body, old_name, new_name, is_definition }` returns `{ body, replacements }`. It walks the AST and renames only genuine identifier references and declarations. It leaves alone strings, template text, comments, regex literals, member names and longer identifiers. A shorthand property `{ old }` becomes `{ old: new }`. Nested declarations that shadow the name keep their scope. The Rust client exposes it as `StdioAdapter::rename_symbol_body`.

## Cleanup

The warm `tsgo` overlay dir (`$TMPDIR/sace-tsgo-*`) is removed on stdin EOF, `exit`, SIGTERM, SIGINT and SIGHUP. `StdioAdapter` closes the sidecar's stdin first and waits up to 150 ms before it falls back to SIGKILL.

## Tests

`npm test` builds the adapter and runs `src/__tests__/*.test.ts` with `node --test`.

## Implementing Another Language Adapter

Any language (Go, Python, Rust, JVM/CLR) plugs into `sace-engine` (via `sace-adapter-stdio`) and `sace-server` with zero Rust core changes. Spawn a stdio sidecar accepting one JSON-RPC request per line for `import_repo`, `project_container`, `validate_scoped`, `impacted`, `compute_derived_writes`, and `classify_compat` (matching `adapters/ts/src/protocol.ts`), then pass its language and command to `sace-server repo register --adapter`.
