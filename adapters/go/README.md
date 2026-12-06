# Go Language Adapter (`adapters/go/`)

The Go adapter is a stdio JSON sidecar, written in Go, that speaks the same `LanguageAdapter` protocol as the TypeScript, Rust, PHP and Python adapters (`crates/sace-adapter-stdio/src/lib.rs`). It runs on the unchanged `sace-engine` and `sace-server`; the only Go-specific code in the Rust core is test classification (`crates/sace-engine/src/impact.rs`) and `go test` narrowing (`crates/sace-sgp/src/test_runner.rs`).

- **Language id:** `go`. **Files:** `.go`, including `*_test.go`.
- **Standard library only:** `go/parser`, `go/ast`, `go/types`, `go/printer`, `go/format`. Validation shells out to the `go` command (`go list`, optionally `go vet` / `go build`), so new Go syntax arrives with a toolchain bump rather than a parser rewrite. `go.mod` has no `require` lines.
- **Never mutates the repo:** validation type-checks a private mirror of the overlay snapshot, never `repo_root`.

## Architecture

```text
             import_repo / analyze_symbol                     validate_scoped
  .go files ──► go/parser + go/ast ──► symbols ──► go/types refs ──► project ──► mirror ──► go list -export + go/types ──► diagnostics
                (internal/extract)    contracts    (internal/refs)   (internal/project)      (internal/check)              (symbol_id:line)
                                      (internal/contract)
```

`cmd/sace-adapter-go` is the binary. `backends.go` registers one bridge per protocol role, and the `bridge_*.go` files translate between the wire types of `internal/protocol` and each backend's own model:

| Protocol method | Bridge | Backend package(s) | What it does |
| --- | --- | --- | --- |
| `initialize`, `shutdown` | - | `internal/server` | Adapter name, protocol version, method list, registered roles. |
| `import_repo`, `import_files` | `bridge_extract.go` | `extract`, `contract`, `refs` | One container per `.go` file, one symbol per top-level declaration, contracts and refs filled, every hash computed. `import_files` resolves refs against the whole workspace but returns only the requested files. |
| `parse_symbol` | `bridge_extract.go` | `extract`, `contract` | Accepts exactly one top-level declaration (leading comments and directives allowed); anything else is `ok: false` with a located syntax error. |
| `analyze_symbol` (+ `resolve_and_extract`, `extract_contract`) | `bridge_refs.go` | `refs`, `contract`, `extract` | Re-resolves one (edited) symbol's edges with `go/types`, plus its contract and doc. |
| `impacted` | `bridge_refs.go` | `refs` | Exact reverse impact: resolved dependents, pending `Unresolved` names the target now provides, method-set and interface-implementor changes. |
| `classify_compat` | `bridge_refs.go` | `contract` | `Identical`, `Compatible`, `Breaking` or `Unknown` (see Contracts). |
| `compute_derived_writes` | `bridge_check.go` | - | Always empty: a Go edit never implies an edit of another symbol. |
| `validate_scoped` | `bridge_check.go` | `project`, `check` | Projects every Go container of the overlay and type-checks the affected packages and their reverse dependents in an isolated mirror. |
| `project_container` | `bridge_project.go` | `project` | Renders a container back to source plus a byte-exact `SymbolMap`. Untouched gofmt-clean files round-trip byte for byte. |
| `rename_symbol_body` | `bridge_rename.go` | `rename` | AST-aware identifier rename (never strings, comments, struct tags or shadowing locals). |
| `plan_move_containers` | `bridge_move.go` | `refs` edges, `rename`, `extract` | File moves, including moves to another package (see Moves). |

Containers map one-to-one to files. File-level comments, build constraints, the `package` clause and the `import` declarations form the container's `external_imports` header (verbatim chunks); everything after it is an ordered list of symbols.

## Symbol Model

Ids are minted at import time: containers are `ctr_go_<first 16 hex of sha256(path)>`, symbols are `go:<path>::<display name>` (for example `go:pkg/math/add.go::Add`, `go:pkg/math/add.go::(*Accumulator).Push`). Symbols created later through SGP get ids from the core.

| Go construct | SACE kind | Display name | Notes |
| --- | --- | --- | --- |
| `func F(...)` | `function` | `F` | Includes generic functions. Repeated names (`init`, `_`) get `init#2`, `init#3`, ... in source order. |
| `func (r *T) M(...)`, `func (r T) M(...)` | `method` | `(*T).M`, `T.M` | Keyed by receiver, so `(*T).Close` and `U.Close` are distinct symbols. Methods are top-level symbols (`parent_id` is `null`); the link to `T` is a `TypeRef` edge. |
| `type T struct { ... }` | `struct` | `T` | Namespace `type`. |
| `type I interface { ... }` | `interface` | `I` | Namespace `type`. |
| `type ID int`, `type A = B` | `type`, `type_alias` | `ID`, `A` | Defined types and aliases, including generic ones. |
| `const X = ...`, `var x = ...` | `const`, `var` | `X`, `x` | A `//go:embed` directive stays with its `var`. |
| `const ( ... )`, `var ( ... )`, `type ( ... )`, `var a, b int` | `const_group`, `var_group`, `type_group` | first name | A grouped block is one symbol (`iota` makes its order semantic). |

Visibility is `public` for exported names (methods: exported name on an exported receiver type) and `internal` otherwise. `source_line` is the 1-based line of the declaration keyword.

### Contracts

A contract is the canonical, whitespace-normalized surface of a declaration (`internal/contract`): what a dependent can rely on, and nothing else.

```go
func Quote(context.Context, []Item) (Money, error)   // parameter and result names dropped
func (*Cart) Add(Item, int) error                     // receiver name dropped, pointer kept
func Map[τ0 any, τ1 any]([]τ0, func(τ0) τ1) []τ1       // type parameters alpha-renamed
```

Function bodies and parameter names are never part of the contract, so body-only edits never re-validate callers. Struct contracts list every field (unexported ones included, since same-package code depends on them), interface contracts their sorted method set, constants their folded value. `classify_compat` reports `Breaking` for any change to a parameter, result or receiver type, a removed field or method, or a changed constant; appended struct fields and a pointer-to-value receiver relaxation are `Compatible`.

## Build Constraints and Directives

Compiler directives are kept byte-for-byte and attached to the declaration they govern:

| Directive | Where it lives in SACE |
| --- | --- |
| `//go:build linux && amd64` (and legacy `// +build`) | Container header, projected before the `package` clause. Files that are build-constraint twins (`fast_amd64.go` / `fast_generic.go`) are separate containers with separate symbols. |
| `//go:embed static/*` | Part of the `var` symbol directly below it. The `import _ "embed"` it needs stays in the header. |
| `//go:generate`, `//go:noinline`, `//go:nosplit`, `//go:linkname`, `//export F` | Part of the body of the declaration that follows them. |
| cgo preamble + `import "C"` | Header (the preamble comment and `import "C"` stay together). |
| `// Code generated ... DO NOT EDIT.` | Header. The file is imported and round-tripped like any other. |

## Run

Build the sidecar (Go 1.22 or newer):

```bash
(cd adapters/go && go build -o "$HOME/.sace/bin/sace-adapter-go" ./cmd/sace-adapter-go)
"$HOME/.sace/bin/sace-adapter-go" --version   # sace-adapter-go 0.1.0 (sace-stdio/1)
```

Register a Go module (or a polyglot repo) with `sace-server`; repeat `--adapter` for every language in the repo:

```bash
~/.sace/bin/sace-server repo register \
  --data-dir ~/.sace/data \
  --id mygo \
  --root /abs/path/to/go/module \
  --adapter go=$HOME/.sace/bin/sace-adapter-go \
  --adapter markdown=builtin \
  --import --agent setup
```

The raw sidecar reads one JSON request per stdin line and writes one response per stdout line (`{"id":1,"method":"import_repo","params":{"repo_root":"/abs/module"}}`), so it can also be driven by hand:

```bash
~/.sace/bin/sace-adapter-go < requests.jsonl
```

See [SGP setup](../../docs/SGP_SETUP.md) for tokens, client configuration and running `sace-server` as a service.

### Environment

| Variable | Effect |
| --- | --- |
| `SACE_REPO_ROOT` | Repository root for `validate_scoped` / `analyze_symbol` / `plan_move_containers` when this process has not imported the repo itself (`sace-server` sets it). |
| `SACE_GO_BIN` | The `go` command used for validation (default: `go` on `PATH`). The usual `GOFLAGS`, `GOPROXY`, `GOPRIVATE`, `GOCACHE`, `GOMODCACHE` and `GOTOOLCHAIN` apply. |
| `SACE_GO_ENGINE` | Validation backend: `auto` (default: `go/types`, falling back to `go vet` for cgo packages), `types`, `vet` or `build`. |
| `SACE_GO_SCRATCH_DIR` | Persistent parent directory for validation mirrors (default: a per-process temp dir, removed on exit). |
| `SACE_GO_TIMEOUT_SECS` | Timeout of every `go` subprocess (default 600). |
| `SACE_EXCLUDE` | Extra comma-separated directory names `import_repo` skips. |

`import_repo` skips `vendor/`, `testdata/`, `node_modules/`, `target/`, `dist/`, dot-dirs and `_`-prefixed directories, matching the `go` tool's own rules. A file that does not parse is logged to stderr and left out of the snapshot (it stays untouched on disk).

## Validation (`validate_scoped`)

Every Go container of the overlay is projected into a mirror of the enclosing module (or `go.work` workspace), the packages owning a projected file plus all their reverse dependents (test imports included) are type-checked, and every error is mapped back to `symbol_id:line` (the line counts from the start of the symbol body):

1. **Syntax errors** from `go/parser`.
2. **Type errors** from `go/types`: undefined names, mismatched types, wrong argument counts, missing returns, unused imports and variables.
3. **Broken callers and implementations:** a breaking signature change is reported at every caller line in every package; a method-set change at the assignments and assertions it breaks.

Errors in files without a projection are attributed to `__module__`, toolchain faults to `__adapter__`. If the `go` toolchain is missing, the repository root is unknown, or `go list` fails for a reason that is not a diagnostic, validation fails closed instead of passing. A moved file is removed from the mirror at its old path, so its declarations cannot linger in the source package.

## Moves (`plan_move_containers`)

A move inside one directory is a pure rename. A move to another directory moves the file to another package, so the plan also rewrites its `package` clause (to the destination package, else the directory name) and, using the resolved `refs` edges of the snapshot:

- other packages importing the source package: `src.Name` -> `dst.Name` for moved names (import added, source import dropped once unused);
- the source package: `Name` -> `dst.Name`; the destination package: `src.Name` -> `Name`;
- the moved file: names left behind become `src.Name`, `dst.Name` becomes `Name`.

A move that would reference an unexported name across the new package boundary is refused with an error rather than planned. Every rewritten body and header is re-validated by the core before commit.

## Test Runner Integration

`run_tests` runs any `go test` command in a scratch workspace projected from a transaction or ref:

```text
run_tests { "tx_id": 7, "command": "go", "args": ["test", "./..."] }
```

`find_impacted_tests` follows `refs` edges back from the changed symbols to the top-level `Test*`, `Benchmark*`, `Fuzz*` and `Example*` functions of `*_test.go` files that reach them (runner `go`). With `impacted_only: true`, `run_tests` narrows a `go test` command to exactly those tests with one anchored filter, placed before any `-args`:

```bash
go test ./... -run '^(TestCartAdd|TestQuote)$'
```

The full command runs instead (and `impact_note` says why) when the impact plan falls back (for example after an edit to `go.mod`, `go.sum`, `go.work` or `go.work.sum`), when the caller already passes its own `-run`, or when no Go test is impacted. Testify suite methods (`func (s *S) TestX()`) are not selectable by `-run` alone; a change reaching only them falls back through its test-file path. Every `run_tests` child gets `GOPATH`, `GOMODCACHE` and `GOCACHE` redirected to a per-repo directory under the system temp dir whenever the inherited location would lie inside the repository, so `go` never writes into it; caches outside the repository are reused as is. `go test` runs count against `sace-server`'s non-Cargo `run_tests` cap. `go test` caches passing packages in `GOCACHE`; add `-count=1` to force a re-run.

## Tests

```bash
(cd adapters/go && go vet ./... && go test -race ./...)
cargo test -p sace-sim --test it go_adapter -- --nocapture
```

`cmd/sace-adapter-go/main_test.go` drives every protocol method through the real request loop and registered backends against `testdata/sample-mod` (import, refs, impact, contracts, byte-exact projection, `go/types` validation of a breaking change, renames and a cross-package move that type-checks). The `sace-sim` suite (`crates/sace-sim/tests/it/go_adapter_e2e.rs`) drives the fixture through the engine and in-process SGP runtime (concurrent same-file edits, breaking-signature rejection at exact caller lines, renames, surgical `export_git`, `run_tests` on staged sources, hostile bodies) and, with a Go toolchain, the real sidecar. Set `SACE_GO` to the `go` binary and `SACE_GO_ADAPTER` to a prebuilt sidecar to skip the in-test `go build`; without `go` on `PATH` the live steps print a `SKIP` line.

## Limitations

- **Build contexts:** files excluded by build constraints under the host `GOOS`/`GOARCH` are imported and round-tripped, but only type-checked under the host build context.
- **cgo:** files that `import "C"` are parsed and projected; type-checking them needs a working C toolchain (`auto` falls back to `go vet`).
- **Grouped declarations:** a `const ( ... )` or `var ( ... )` block is one symbol, so two agents editing different constants in the same block conflict. Split independent constants into separate declarations to edit them concurrently.
- **Static edges only:** calls through `reflect`, `//go:linkname`, `plugin` or interface values whose dynamic type is unknown produce no exact edge (`*.Name` `Unresolved` edges mark ambiguous receivers). Use `list_unresolved` and `graph_health` to find these gaps.
- **Generated code:** files marked `// Code generated ... DO NOT EDIT.` can be edited, but `go generate` will overwrite those edits. The adapter never runs `go generate`.
- **Dependencies are read-only:** `vendor/` and the module cache are never containers; uses of packages outside the workspace are `Unresolved` edges keyed `<import path>#<Name>`.

## Related Docs

- [Writing a SACE Language Adapter](../../docs/WRITING_AN_ADAPTER.md)
- [Maintenance Surface: Ring 1 inventory](../../docs/MAINTENANCE_SURFACE.md#ring-1-maintenance-inventory-language-adapters)
- [SGP setup](../../docs/SGP_SETUP.md)
