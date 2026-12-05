# Architecture

This is the short map of the Rust workspace: which crate owns what, and which invariants the
crate graph enforces. For the protocol design (three layers, delta snapshots, indexing, sync)
read [`ARCHITECTURE.md`](./ARCHITECTURE.md). For the formal models read
[`VERIFICATION.md`](./VERIFICATION.md).

## Crate DAG

```text
                    sace-model            pure data + content hashing
                        │
                    sace-engine           pure deterministic state machine
          ┌─────────────┼──────────────┬──────────────┐
  sace-store-sqlite  sace-adapter-stdio  sace-git      sace-sim
  (rusqlite, zstd)   (spawns adapters)   (spawns git)  (DST runner, MockAdapter)
          └─────────────┼──────────────┘
                     sace-sgp             composition root: MCP server lib + `sace-sgp` binary

  xtask                                   std-only automation, depends on nothing
```

Edges point downward. The graph is acyclic and flat: every I/O crate depends only on
`sace-model` and `sace-engine`, never on another I/O crate. `sace-sgp` is the only crate that
wires concrete implementations together. `sace-host` is a std-only leaf with no SACE
dependencies, shared by the adapters, `sace-sgp` and `sace-server` for host OS quirks.

| Crate | Owns | May NOT |
|---|---|---|
| `sace-model` | `SymbolVersion`, `Container`, `Snapshot`, `Commit`, `Contract`, `DependencyEdge`, `EdgeKind`, `Face`, `ScopeKey`, `Diagnostic`, `ProjectedContainer`, `SymbolMapEntry`, `sha256_hex`, `content_hash` | do any I/O; depend on anything but `serde`, `serde_json`, `sha2` |
| `sace-engine` | `ObjectStore` + `MemoryStore`, `LanguageAdapter`, `Clock`/`SimClock`, `CommitEngine` (2PC, `rebase_tx`), `MergeEngine`, `WarningCursor`, pure PR slicing (`slice::{plan_slices, slice_pr, splice_container_text, …}`) | touch `std::fs`/`process`/`net`/`env`, read a clock, spawn threads, know about SQLite or any language |
| `sace-store-sqlite` | `SqliteStore` (WAL, O(k) deltas, FTS5, reverse edges, delta-safe GC), `StoreStats` | be depended on by the engine |
| `sace-adapter-stdio` | `StdioAdapter`: JSON-RPC stdio client for any language sidecar | know any language's semantics |
| `sace-git` | `export_surgical`, `export_full`, `materialize_slices_{git,dir}`, `sync_from_git` | contain logic that does not need `git` or the filesystem (that goes in `sace_engine::slice`) |
| `sace-host` | `plain_path`, `canonical_plain`, `link_any`, `resolve_program` / `find_program`, `spawn_bounded` / `wait_bounded` / `kill_tree`: `PATHEXT` `.cmd` shims, verbatim `\\?\` paths, symlink privilege and process-tree kill handled once | be depended on by `sace-model` or `sace-engine`; hold logic that never touches the host |
| `sace-sgp` | MCP JSON-RPC 2.0 dispatcher (`SgpServer`) + `sace-sgp` binary + the sandboxed `run_tests` runner (`test_runner`: scratch workspace, no-shell test subprocess, timeout + process-group kill, bounded output, RAII cleanup and GC pin) | hold protocol logic (it only routes tools to engine calls; `CommitEngine::tx_overlay_snapshot` builds what a staged tx would commit) |
| `sace-sim` | `SplitMix64`, `MockAdapter`, `SimConfig`/`SimSummary`/`run_seeded_dst`, and the one integration-test binary `tests/it/` | be depended on by production crates |

## Invariants and what enforces them

1. **Determinism.** Same inputs give the same hashes, snapshot ids, merge results and DST
   traces on every machine.
   - The `clippy.toml` bans `HashMap`/`HashSet` (use `BTreeMap`/`BTreeSet`) and bans
     `SystemTime::now`/`Instant::now`. Time enters only through the injected `Clock`.
   - `sace-model` and `sace-engine` have their own stricter `clippy.toml`, which additionally
     bans `std::fs`, `std::process`, `std::env`, `std::net` and `std::thread::spawn`.
     Clippy does not merge config files, so `cargo xtask check-clippy-config` checks that
     each per-crate file still contains every root rule.
   - The engine never reads OS state. Cross-process uniqueness for GC pin keys is injected
     with `CommitEngine::with_pin_namespace` (`sace-sgp` passes its pid).
2. **Content addressing is byte-stable.** Every container, snapshot and commit id is
   `sace_model::content_hash` over the exact `serde_json` encoding. Changing that encoding
   re-addresses every stored object and breaks
   `crates/sace-sim/tests/fixtures/legacy_v0_store.db`.
3. **I/O lives in exactly one crate per kind.**
   - SQLite and zstd: `sace-store-sqlite`.
   - Adapter subprocesses: `sace-adapter-stdio`.
   - `git` and working trees: `sace-git`.
   - Test-command subprocesses and their scratch workspaces: `sace-sgp::test_runner`.
   - The crate graph enforces this, since the engine cannot name these crates. `deny.toml`
     also bans `rusqlite`/`zstd` as a direct dependency anywhere else. The one exception is
     `sace-sim`, which uses `rusqlite` dev-only to assert on-disk schema invariants.
4. **No silent storage failure.**
   - `ObjectStore::{put_snapshot, put_commit, pin_snapshot, narrow_pin}` return `Result`. A
     pin that failed to persist would let `gc_sweep` reclaim a snapshot an open transaction
     still reads (`models/gc.qnt`).
   - `unpin` is the one deliberate best-effort call. It runs on error paths, and a failed
     unpin only leaks storage.
5. **No panics in production code.**
   - `unwrap_used`, `expect_used` and `panic` are denied workspace-wide.
   - The single audited exception is `content_hash`: `serde_json` cannot fail on its
     String-keyed derive types, and panicking beats hashing a fallback that could collide.
6. **No unsafe code.** `unsafe_code = "forbid"` is set in every crate.

## Where things go

- **Pure logic** (diffing, slicing, merging, validation orchestration) goes in `sace-engine`,
  with a Quint model in `models/` and, where it matters, a Lean proof in `proofs/`.
- **Starting an external tool** (finding its program, its working directory, linking its
  dependencies, its deadline) goes through `sace-host`, never a bare `Command::new("tool")`:
  npm and pip tools are `.cmd` shims on Windows, and a timed-out shim leaves its child running.
- **A new storage backend** is a new `sace-store-*` crate implementing `ObjectStore`.
- **A new language** is a stdio sidecar under `adapters/`, needing zero Rust changes. A
  non-stdio transport would be a new `sace-adapter-*` crate.
- **A new integration suite** is a new `mod` in `crates/sace-sim/tests/it/main.rs`, never a
  new file directly under `tests/`. One test binary links much faster than one per file.
