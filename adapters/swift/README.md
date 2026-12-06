# Swift Language Adapter (`adapters/swift/`)

The Swift adapter (Issue #11) is a stdio sidecar that implements the same JSON-RPC `LanguageAdapter` protocol as the other sidecars ([`crates/sace-adapter-stdio/src/lib.rs`](../../crates/sace-adapter-stdio/src/lib.rs)) for Swift and SwiftPM codebases. It runs on the unchanged `sace-engine` and `sace-server`: nothing in the Rust core depends on this package, and every symbol, container and contract it emits carries `language: "swift"`.

- **Parser:** Apple's [`swift-syntax`](https://github.com/swiftlang/swift-syntax) (Apache-2.0), `600.0.0..<602.0.0`. Its major versions track Swift compiler releases, so new Swift syntax usually arrives with a dependency bump. A zero-dependency build replaces it with a hand-written lexer.
- **Static only:** the adapter parses source. It never builds or runs the code it imports or validates.
- **Wire model:** [`Sources/SaceAdapterSwift/Protocol.swift`](Sources/SaceAdapterSwift/Protocol.swift) mirrors `crates/sace-model/src/lib.rs` and `crates/sace-engine/src/adapter.rs` field for field, with explicit snake_case `CodingKeys`.

## Build

The manifest is [`Package.swift`](Package.swift) (`swift-tools-version:5.10`, so Swift 5.10 or newer on macOS 13+ or Linux). Three build modes are selected by environment variables read when the manifest is evaluated:

```bash
cd adapters/swift
swift build -c release                         # full adapter, parses with swift-syntax
SACE_SWIFT_ZERO_DEP=1 swift build -c release   # no third-party dependency (lexer fallback)
SACE_SWIFT_SCAFFOLD=1 swift build              # protocol-only: fail-closed stub services
```

The binary is `adapters/swift/.build/release/sace-adapter-swift`. Scaffold mode compiles stand-ins from `Main.swift` instead of the service files (`Extract.swift`, `Contracts.swift`, `Refs.swift`, `Check.swift`, `Project.swift`, `Rename.swift`), so the wire protocol can be tested while those services land.

## Run

Register the sidecar under the `swift` key, next to the other adapters (see [`docs/SGP_SETUP.md`](../../docs/SGP_SETUP.md)):

```bash
~/.sace/bin/sace-server repo register \
  --data-dir ~/.sace/data \
  --id myrepo \
  --root /abs/path/to/myrepo \
  --adapter swift=/abs/path/to/sace/adapters/swift/.build/release/sace-adapter-swift \
  --adapter markdown=builtin \
  --import --agent setup
```

From Rust:

```rust
let adapter = StdioAdapter::spawn("swift", SoundnessMode::StaticSound,
                                  "adapters/swift/.build/release/sace-adapter-swift", &[])?;
```

## Protocol Methods

One JSON request per stdin line, one JSON response per stdout line, answered strictly in order. Errors are plain strings (`{"id": n, "ok": false, "error": "..."}`), not JSON-RPC `{code, message}` objects.

| Method | What it does |
| --- | --- |
| `initialize` | Handshake: adapter name, version and parser backend (`swift-syntax` or `zero-dep`). |
| `import_repo`, `import_files` | Walk `.swift` files and turn each declaration into a `SymbolVersion`. Build output and vendored code are skipped (`.build`, `.swiftpm`, `DerivedData`, `Pods`, `Carthage`, `node_modules`, `vendor`, dot-dirs). |
| `parse_symbol` | Report a body's kind, name and visibility for `create_symbol`. |
| `analyze_symbol` | Re-extract a symbol's `refs` and contract against the current snapshot. |
| `project_container` | Rebuild a `.swift` file deterministically, with a byte-exact `SymbolMap`. |
| `validate_scoped` | Check only the `to_check` symbols and return diagnostics. |
| `impacted` | Live symbols with a resolved edge to the target. |
| `compute_derived_writes` | Contract changes that an edit forces on other symbols. |
| `classify_compat` | Compare two contracts: `Identical`, `Compatible`, `Breaking` or `Unknown`. |
| `rename_symbol_body`, `plan_move_containers` | Rename identifiers inside a body, and plan file moves. |

## Test Impact

`find_impacted_tests` and `run_tests(impacted_only: true)` treat Swift as follows. These are engine rules in `crates/sace-engine/src/impact.rs` and `crates/sace-sgp/src/test_runner.rs`, pinned by `swift_adapter_e2e`.

- **Test classification:** `classify_test` recognizes Swift tests under the `swift` runner: Swift Testing `@Test` functions (any file), `XCTestCase` `func test*()` instance methods without parameters (in test files: `*Tests.swift`, `*Test.swift`, or under a `Tests/` / `*Tests/` directory), and test-bearing types (`XCTestCase` subclasses, `@Suite`s, types declaring `@Test` functions, test-file types and extensions declaring `XCTest` methods), which select all of their tests by name. Methods qualified by the adapter as `Suite.method` keep that name. Polyglot repositories are covered too: an edit reaching only Swift tests selects those Swift tests even when the snapshot also holds Rust, Python, PHP or JS tests.
- **Manifests force a full run:** editing `Package.swift` or an Xcode `project.pbxproj` always sets `fallback_to_full`, because those files are build inputs for every target.
- **`swift test` narrowing:** `swift test` (and `swift-test`) is a recognized runner. `impacted_only` appends one `--filter` regex that ORs every impacted test, with `Suite.method` written as `Suite[./]method` so it matches both the `XCTest` specifier `<Target>.Suite/method` and the Swift Testing id `<Module>.Suite/method()`. A command that already selects tests (`--filter`, `-s`, `--specifier`) runs as given, because a second `--filter` would widen the caller's selection. `run_tests` also gives every `swift build` / `swift test` / `swift run` a `--scratch-path` outside `repo_root` (unless the caller passes `--scratch-path` / `--build-path`), so SwiftPM never writes the repository's `.build/`.
- **`xcodebuild test` narrowing:** each impacted Swift test becomes `-only-testing:<Target>/<Class>` (a class or struct) or `-only-testing:<Target>/<Class>/<method>` (a method whose name is qualified as `Class.method`). `<Target>` is the nearest enclosing `*Tests` directory, such as `CoreTests` for `Tests/CoreTests/ModelTests.swift`. If the class of an unqualified method cannot be derived, or no `*Tests` directory exists, the full command runs instead.

## Fixture and Tests

[`Tests/Fixtures/SamplePkg/`](Tests/Fixtures/SamplePkg/) is a small multi-target SwiftPM package used by the end-to-end suite and by adapter tests:

| File | Covers |
| --- | --- |
| [`Package.swift`](Tests/Fixtures/SamplePkg/Package.swift) | `Core` library, `App` executable depending on it, `CoreTests` test target. |
| [`Sources/Core/Model.swift`](Tests/Fixtures/SamplePkg/Sources/Core/Model.swift) | `enum`, `struct`, `protocol`, `actor`, a conformance extension, a constrained `extension Array where Element == Money`, and a `@Sendable` closure parameter with a default value. |
| [`Sources/App/Main.swift`](Tests/Fixtures/SamplePkg/Sources/App/Main.swift) | `@main` entry point, cross-target `import Core`, a global `@Sendable` closure. Prints `TOTAL 97.20 USD`. |
| [`Tests/CoreTests/ModelTests.swift`](Tests/Fixtures/SamplePkg/Tests/CoreTests/ModelTests.swift) | `XCTestCase` with sync and `async` tests, an `extension ModelTests` adding a test, and a Swift Testing `@Suite` with `@Test("display name")`, parameterized `@Test(arguments:)` and a task group using `@Sendable` closures. |

Run the Rust end-to-end suite (no Swift toolchain needed):

```bash
cargo test -p sace-sim --test it swift_adapter
```

[`crates/sace-sim/tests/it/swift_adapter_e2e.rs`](../../crates/sace-sim/tests/it/swift_adapter_e2e.rs) slices the fixture's declarations into a `swift` snapshot and drives the in-process SGP runtime over SQLite. It checks commit, conflict and rebase, `callers` across targets, `find_impacted_tests` soundness for Swift seeds (including a mixed Rust + Swift snapshot, where editing `Money` must select the Swift suites under the `swift` runner), the `Package.swift` fallback, and `swift test` / `xcodebuild` narrowing. When `swift` is on `PATH`, it also runs `swift build`, `swift run App` and `swift test` on a scratch copy of the fixture. When the adapter binary is also built (or `SACE_SWIFT_ADAPTER` points to it), it imports the fixture through the real sidecar. Without a toolchain, those live checks print `SKIP` and pass.

## Maintenance

The Swift adapter is a Ring 1 adapter in [`docs/MAINTENANCE_SURFACE.md`](../../docs/MAINTENANCE_SURFACE.md). Update that entry when the `swift-syntax` range, the minimum toolchain or the regression suites change. The protocol contract every sidecar follows is in [`docs/WRITING_AN_ADAPTER.md`](../../docs/WRITING_AN_ADAPTER.md).
