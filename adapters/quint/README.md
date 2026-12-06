# Quint Language Adapter (`adapters/quint/`)

The Quint adapter speaks the same stdio JSON-RPC `LanguageAdapter` protocol as the other sidecars (see [`crates/sace-adapter-stdio`](../../crates/sace-adapter-stdio/src/lib.rs) and [Writing an Adapter](../../docs/WRITING_AN_ADAPTER.md)), for [Quint](https://github.com/informalsystems/quint) specifications (`.qnt`). With it, several agents can write, refine and check formal models one declaration at a time, with `sace-engine` and `sace-server`.

The protocol models in [`models/`](../../models/README.md) are SACE's own Quint specifications. The adapter is tested on all of them.

- **Runtime:** a Node ESM package (`dist/index.js`, built with `tsc`). It wraps the official `@informalsystems/quint` front end, which is a regular dependency in `package.json`.
- **Language / soundness:** container and symbol language `quint`, `SoundnessMode::StaticSound`. Quint is statically typed and resolves every name, so the adapter checks the graph exactly.
- **Issue:** [#9](https://github.com/sace-dev/sace/issues/9).

## Build and Run

```bash
cd adapters/quint
npm ci
npm run build          # tsc -> dist/
npm test               # tsc && node --test dist/__tests__/*.test.js

# Raw sidecar (one JSON request per stdin line, one response per stdout line)
node adapters/quint/dist/index.js

# Register the Quint repository
sace-server repo register --data-dir ~/.sace/data --id my-quint \
  --root /abs/path/to/models --adapter quint=node,/abs/path/to/adapters/quint/dist/index.js --import
```

From Rust:

```rust
let adapter = StdioAdapter::spawn("quint", SoundnessMode::StaticSound,
                                  "node", &["adapters/quint/dist/index.js"])?;
```

The extra method `initialize` reports the sidecar's name, version, Quint version, file extensions (`[".qnt"]`), the methods it serves, and which internal modules are built (`extract`, `contracts`, `refs`, `check`, `project`, `rename`). If a module is missing, its protocol methods fail closed with `ok: false`. The exceptions are `impacted`, `classify_compat` and `compute_derived_writes`, which fall back to conservative built-ins.

## Symbol Model

- **Containers:** one per `.qnt` file (container kind `quint_file`). A file may hold several `module <Name> { ... }` blocks.
- **Symbols:** each module is a `module` symbol, and each declaration inside it is its own symbol whose `parent_id` is that module. A module symbol's body is the module text with its members cut out and replaced by the marker comment `/* sace:members */` (`module bank {\n/* sace:members */}\n`), so the module owns its header, the closing `}` and any text around them. The marker is a Quint block comment, so a module body is valid Quint on its own; an agent may also write a module without it (`module M {\n}`), which is laid out canonically. Display names are bare (`withdraw`). The module qualifier is in `namespace` (`bank::value`, `bank::type`, `bank::import` for imports and instances, `bank::export`), and a duplicate name in one namespace gets a ` #2` suffix. Declaration kinds:

| Quint declaration | SACE `kind` |
| --- | --- |
| `module M { ... }` | `module` |
| `type T = ...` (aliases, records, sum types) | `type` |
| `const C: T` | `const` |
| `assume a = ...` | `assume` |
| `var v: T` | `var` |
| `pure val` / `pure def` | `pure_val` / `pure_def` |
| `val` / `def` | `val` / `def` |
| `action` (including `init` and `step`) | `action` |
| `temporal` | `temporal` |
| `run` | `run` |
| `import M.*` / `import M.x` / `import M as N` / `... from "./file"` | `import` |
| `import M(C = ...).*` (instance) | `instance` |
| `export ...` | `export` |

- **Bodies:** a declaration's body is the blank lines and comments it owns (`//` and `///` since the previous declaration), the declaration itself and any comment on the same line, dedented by the two-space member indent. When dedenting would not reproduce the source exactly (one-line modules, tabs, odd indentation, CRLF), the body keeps the exact source bytes instead. `doc` is the cleaned `///` block directly above the declaration. `source_line` is the 1-based line of the declaration keyword.
- **Edges:** references inside a module, across modules (`import M.*`, `import M(C = ...).*`) and across files (`import M.* from "./file"`) resolve to the declarations they name. That makes `callers`, `find_impacted_tests` and dependency-closure slices work across specs that span several files.
- **Ordering:** declarations keep their source order, along with their indentation and the blank lines between them. `create_symbol` with `after_symbol_id` / `before_symbol_id` puts a new declaration inside the right module.

## Import (`import_repo` / `import_files`)

Implemented in [`src/extract.ts`](./src/extract.ts) on top of `splitQuintSource` ([`src/project.ts`](./src/project.ts)). Every `.qnt` file under the repository root (skipping dot-directories, `node_modules`, `target`, `dist` and `_apalache-out`) becomes one container. Symbol ids are stable across imports (`sym_` + a hash of path, namespace and display name), so a re-import of an exported tree reproduces the same ids. `refs` and `dep_order` (`import ... from "./file"`) are filled at import time.

Import is lossless by construction: the split is verified to project back to the file byte for byte, and a file that cannot be represented that way (for example, text outside any `module`) fails the import with its path and line instead of being imported lossily. Each `models/*.qnt` file round-trips byte for byte.

## Moves (`plan_move_containers`)

Implemented in [`src/project.ts`](./src/project.ts). A moved file keeps all of its declarations. Every `import ... from "<path>"` is rewritten so it still reaches its target, both inside the moved files (relative to their new directory) and in every file that imports a moved file. The original style is kept (`./` prefix, explicit `.qnt` suffix or none). Quint has no other path-bearing syntax, so the plan never carries advisory edits.

## Contracts

Implemented in [`src/contracts.ts`](./src/contracts.ts). Contracts are canonicalized from tokens: comments are dropped and whitespace is normalized, so the canonical form is idempotent.

- **`def` / `pure def` / `action` / `val` / `pure val` / `temporal`:** the qualifier, the name, the type parameters, the parameter list and the explicit type annotation. If every type is written out, the body is not part of the contract, so an edit inside a proof or a body leaves the hash unchanged. If a type is inferred, the canonical body is folded into the contract and `classify_compat` answers `Unknown` rather than `Breaking`.
- **`type` / `const` / `var` / `assume` / `import` / `export`:** the full canonical declaration.
- **`run`:** an isolated leaf (`run <name>`). Agents can add or edit independent witness tests and invariants in the same module without conflicting.

## Checking (`validate_scoped`)

Implemented in [`src/check.ts`](./src/check.ts). A persistent in-memory mirror holds every projected `.qnt` file together with its `SymbolMap`. Each `validate_scoped` call re-projects the containers of the (overlay) snapshot into the mirror, drops files the snapshot no longer has, and checks every file that holds a symbol to check. It runs Quint's own front end:

1. parsing (the entry file and every file it imports),
2. `import ... from "./other"` resolution against the mirror (`./other` and `./other.qnt`, relative to the importing file),
3. name resolution and declaration toposort,
4. type inference, effect inference and mode checking. Mode checking catches a `pure def` with parameters that reads a `var` or calls an `action` (`[QNT200] pure def operators may not interact with state variables ...`). Type checking catches errors such as `[QNT000] Couldn't unify int and str`.

Every Quint location maps back through the `SymbolMap` to an exact SACE `symbol_id` and a 1-based line within that symbol. A location in a generated region (module header, projected imports) maps to `__generated__`. Results are cached per entry file and keyed on the versions of every file the entry touched, so an edit invalidates only the importers that depend on it.

The preferred backend loads `@informalsystems/quint` once, in-process, so a commit check takes milliseconds instead of a cold Node + Quint start. If the library API cannot be loaded, the mirror falls back to the `quint typecheck --out` CLI on an on-disk copy that it rewrites incrementally.

Known upstream limit: Quint (checked with 0.34 and 0.35) does not report a nullary `pure def p = v` that reads a `var`. Only parameterized `pure def` operators get `QNT200`.

### Environment Variables

- `SACE_QUINT_MODULE`: path to an `@informalsystems/quint` package directory (or any file inside it) to load instead of the adapter's own dependency in `adapters/quint/node_modules`.

## Tests

| Suite | Command | Covers |
| --- | --- | --- |
| Adapter unit tests | `npm --prefix adapters/quint test` | Extraction, import, contracts, compat classification, check mirror and diagnostic mapping, move planning, the dispatcher |
| End-to-end (`sace-sim`) | `cargo test -p sace-sim --test it quint_adapter` | [`quint_adapter_e2e.rs`](../../crates/sace-sim/tests/it/quint_adapter_e2e.rs): see the list below |

The end-to-end suite drives the real sidecar through `sace-engine`, `SqliteStore` and the in-process SGP runtime:

1. **Import of `models/*.qnt`:** every model imports into one `quint` container per file. Validation over every symbol reports 0 diagnostics. Projection is byte-identical to the source, and the real `quint typecheck` accepts every projected file.
2. **Concurrent edits in one module:** two agents work on the same base. One edits an `action` and adds a new `run`. The other edits a `val` invariant and an existing `run` in the same module. Both commits land with 0 conflicts, and the projected HEAD passes `quint typecheck` and `quint test`.
3. **Type and effect rejection:** a `pure def` that reads a `var`, and a `val` with a type error, are rejected at commit. Each diagnostic is attributed to the offending symbol. HEAD does not move and the rejected tx stays open.
4. **Surgical round trip:** a surgical `export_git` into a Git working tree writes only the edited `.qnt` file. Module bodies wrap their members, so the engine's text splicer cannot place them and the changed file is written from its lossless projection instead. The `git diff` is still one line, comments and layout are kept, no banner is added, re-import matches HEAD, `quint typecheck` and `quint test` pass, and a second export writes nothing.

The suite needs `node`, and the sidecar must be built (`npm ci && npm run build`). For the `quint` CLI oracle steps it uses `SACE_QUINT_BIN`, then `adapters/quint/node_modules/.bin/quint`, then `models/node_modules/.bin/quint`, then `quint` on `PATH`. Without a CLI, those oracle steps are skipped and a message is printed. Every other assertion still runs.

## Maintenance

This adapter is registered in Ring 1 of the [Maintenance Surface](../../docs/MAINTENANCE_SURFACE.md). It changes when:

- Quint adds declaration or expression syntax,
- `@informalsystems/quint` changes its library API (`parsePhase1fromText`, `analyzeModules`, ...) or its error codes (`QNT000`, `QNT200`, ...),
- the `quint typecheck` / `quint test` CLI output changes.
