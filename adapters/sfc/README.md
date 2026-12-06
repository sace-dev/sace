# Single-File Component Adapter (`adapters/sfc/`)

A stdio JSON-RPC `LanguageAdapter` sidecar for frontend Single-File Components: **Vue (`.vue`)**, **Svelte (`.svelte`)** and **Astro (`.astro`)** (issue #13). It splits each component into script, template and style symbols so several agents can edit one component at once, and it checks component props across parent and child components at commit time.

The wire protocol is the same as the TypeScript adapter's ([`adapters/ts`](../ts/README.md)): one JSON request per line on stdin, one `{ id, ok, result | error }` reply per line on stdout, in request order. The general contract is in [`docs/WRITING_AN_ADAPTER.md`](../../docs/WRITING_AN_ADAPTER.md).

## Languages and Routing

Each dialect is its own SACE language: `vue`, `svelte` and `astro`. There is no combined `sfc` language. Register one sidecar per dialect so the polyglot router can route by symbol language:

```bash
sace-server repo register --data-dir ~/.sace/data --id my-sfc \
  --root /path/to/repo --import \
  --adapter 'vue=["node","/abs/path/to/adapters/sfc/dist/index.js","--dialect","vue"]' \
  --adapter 'svelte=["node","/abs/path/to/adapters/sfc/dist/index.js","--dialect","svelte"]' \
  --adapter 'astro=["node","/abs/path/to/adapters/sfc/dist/index.js","--dialect","astro"]'
```

Without `--dialect` (or with `SACE_SFC_DIALECTS=vue,svelte`), one process serves several dialects. The routes are `DynamicPartial`: template bindings are not fully typed. The server's adapter catalog gives `vue`, `svelte` and `astro` that mode, and the e2e suite passes it explicitly.

## Symbol Model

Each file is one container. Its top-level blocks use one shared vocabulary (`SfcBlockKind` in `src/protocol.ts`):

| Block kind | Vue | Svelte | Astro |
|---|---|---|---|
| `script` | `<script>` | instance `<script>` | `<script>` (client) |
| `script_setup` | `<script setup>` | - | - |
| `script_module` | - | `<script context="module">` / `<script module>` | - |
| `frontmatter` | - | - | `--- ... ---` fence |
| `template` | `<template>` (incl. named slots) | markup outside other blocks (incl. `{#snippet}`) | HTML/JSX template |
| `style` | `<style>` / `<style scoped>` | `<style>` | `<style>` |
| `custom` | custom blocks (`<i18n>`, `<docs>`) | - | - |

Script and frontmatter blocks are split further into their top-level TypeScript / JavaScript declarations, so two agents can edit two functions in one `<script>` without conflict. Each dialect module (`src/vue.ts`, `src/svelte.ts`, `src/astro.ts`) chooses its exact `display_name` / `kind` scheme. Tools and tests should find symbols by path and content, not by name.

**Contracts:** component props (`defineProps` / `withDefaults`, Svelte `$props()`, Astro `interface Props` + `Astro.props`), emitted events and slots.

## Validation

`validate_scoped` (`src/check.ts`) checks script blocks with TypeScript, checks template and style syntax, and checks every parent's `<Child ... />` usage against the child's props contract. Errors are mapped back to the exact SFC `symbol_id` and line. A commit is rejected when:

- a parent leaves out a required prop, or passes a value of the wrong type (for example `count="three"` for `count: number`);
- a child adds a required prop or changes a prop's type while an existing parent still uses the old shape (a parent's `<Child>` usage links straight to the child's props symbols *and* the `interface Props` / `type Props` they name, so editing only the interface still re-checks every parent);
- a block is malformed (unclosed `<script>` / `<style>`, an unterminated Astro frontmatter fence, an unclosed Svelte `{#each}` block, a duplicate Vue `<template>`).

## Projection

`project_container` (`src/project.ts`) rebuilds the file byte for byte. Untouched blocks, their attributes (`lang="ts"`, `scoped`, `setup`, `context="module"`) and the whitespace between blocks are kept exactly. An edited symbol replaces only its own span.

## Build and Test

```bash
cd adapters/sfc
npm ci
npm run build   # tsc -> dist/
npm test        # node --test dist/__tests__/*.test.js
```

End-to-end suite (needs `dist/` built first):

```bash
cargo test -p sace-sim --test it sfc_adapter_e2e
```

`crates/sace-sim/tests/it/sfc_adapter_e2e.rs` runs every scenario for `.vue`, `.svelte` and `.astro`:

- **Import + round-trip:** the `valid/` fixtures import into two containers with separate script-function, template and style symbols, persist through a SQLite store, and project byte-exact. Re-importing the projection is stable. A mixed repo holding all three dialects routes each file to its own sidecar.
- **Concurrent edits:** four agents start from the same base and edit two functions in one script block, the template and the style of the same component. All four commit with zero conflicts, and the merged file equals the original plus exactly those edits.
- **Prop mismatch:** a parent that leaves out a required prop, a parent that passes a wrong-typed literal, and a child that adds a required prop all fail commit validation with a diagnostic on the parent. The `mismatch/` fixtures fail validation too.
- **Malformed blocks:** each `malformed/` fixture is either refused at import or imported losslessly and then flagged by validation. The sidecar stays usable afterwards. A commit that unbalances a valid style block is rejected.

## Fixtures

`fixtures/<dialect>/` holds the shared corpus used by the unit and e2e suites:

| Directory | Contents |
|---|---|
| `valid/` | `Child.*` (typed props `label`/`title`, `count`, optional `tone`; two script functions; template with slots; style) and `Parent.*` (imports `Child` and passes every prop) |
| `mismatch/` | `Parent.*` that leaves out the required text prop and passes `count="three"` |
| `malformed/` | unclosed script, unterminated style, unterminated Astro frontmatter, unclosed Svelte block, duplicate Vue template |

The import walker does not skip `fixtures/`. Import from a single fixture directory or a temporary copy, not from `adapters/sfc` itself.

## Environment Variables

- `SACE_SFC_DIALECTS`: comma-separated dialects to serve when `--dialect` is absent (default: all three).
- `SACE_REPO_ROOT`: source repo root used when a request has no `repo_root` (set by `sace-server`).

## Maintenance

This adapter is registered in Ring 1 of [`docs/MAINTENANCE_SURFACE.md`](../../docs/MAINTENANCE_SURFACE.md). Update that entry when the TypeScript, `vue-tsc`, `svelte-check` or `astro check` dependencies change.
