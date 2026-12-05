# Rust Workspace (`crates/`)

The Rust workspace implements Layer 1 of SACE: deterministic storage, concurrency control, N-way merging, SGP pipeline execution, HTTP server & CLI, and simulation testing. All core maps and sets use `BTreeMap` and `BTreeSet` for deterministic hashing and replay.

## Crates

The dependency DAG and the invariants it enforces are in [`docs/CRATE_ARCHITECTURE.md`](../docs/CRATE_ARCHITECTURE.md).

| Crate | Purpose |
|---|---|
| `crates/sace-model` | Pure, zero-I/O data model: symbols, containers, snapshots, commits, contracts, edges, and byte-stable `content_hash` |
| `crates/sace-engine` | Pure deterministic state machine: `ObjectStore` trait + `MemoryStore`, `LanguageAdapter` trait, `Clock`, handle-only `CommitEngine` + `rebase_tx`, N-way `MergeEngine`, `WarningCursor`, and pure PR slicing (`slice`) |
| `crates/sace-store-sqlite` | `SqliteStore` (WAL, O(k) deltas, zstd blobs, FTS5 trigram, reverse edges, delta-safe GC). The only `rusqlite`/`zstd` user. |
| `crates/sace-adapter-stdio` | `StdioAdapter` JSON-RPC client with closure slicing. The only crate that spawns adapter sidecars. |
| `crates/sace-adapter-rs` | The Rust `LanguageAdapter` (`syn` parsing, `cargo`/`rustc`/`rust-analyzer` validation, module moves), run in process by `sace-server` (`rust=builtin`) and wrapped by the `adapters/rs` stdio sidecar. Its AST side never waits for a running `cargo check`. |
| `crates/sace-git` | Surgical `export_git`, stacked-branch materialization for `slice_pr`, and incremental `sync_from_git`. The only crate that runs `git`. |
| `crates/sace-host` | Std-only host portability helpers for every crate that starts an external tool: `plain_path` (no verbatim `\\?\` path reaches a child), `link_any` (symlink, else a Windows junction or copy), `resolve_program` (a project's `node_modules/.bin` / `.venv` tools, then `PATH`, through `PATHEXT`) and `spawn_bounded` (deadline plus process-tree kill). Never a dependency of `sace-model` or `sace-engine`. |
| `crates/sace-sgp` | SGP execution engine library (`SgpServer`, `sgp`, `write_file`, `move_containers`, `affected_tests`, `seam_signals`, `slice_pr`, and the sandboxed `run_tests` runner in `test_runner`) hosted in-process by `sace-server` |
| `crates/sace-server` | Multi-repo HTTP/HTTPS server (`sace-server`), operator CLI (`sace`), and native agent CLI (`sgp`) serving direct `POST /v1/sgp` and `POST /v1/repos/{repo}/sgp`, REST, SSE `/events`, `GET /v1/health/diagnostics`, and `/metrics` |
| `crates/sace-sim` | Seeded `SplitMix64` deterministic simulation runner, `MockAdapter`, and the single consolidated integration-test binary (`tests/it/`): DST, `proptest`, SQLite memory/GC, `tsgo`/Python/Git E2E, swarm |

## Running SACE (`sace-server` & `sgp`)

See [`docs/SGP_SETUP.md`](../docs/SGP_SETUP.md) for registering repositories, minting Bearer tokens, starting `sace-server serve`, calling `POST /v1/sgp` / `POST /v1/repos/{repo}/sgp`, and using the native `sgp` CLI.

### Core SGP Operations & `run_tests`
- **Read & inspect:** `head`, `list`, `search`, `grep`, `read`, `neighborhood`, `callers`, `branch`, `diff`, `preview`, `impacted`
- **Authoring & transactions:** `edit`, `create`, `delete`, `rename`, `imports`, `write_file`, `move`, `rebase`, `commit`, `abort`
- **Testing:** `test` (`run_tests` — real test command, no shell, against an open staged tx or a committed ref; supports `impacted_only` and `test_status`)
- **Merge, Export & PRs:** `merge`, `pr` (`slice_pr`), `export_git`

`run_tests` projects the staged tx (or committed ref) into a temporary workspace that is always removed, copying scaffolding from `--repo-root` and symlinking `node_modules`, `.venv`, and `venv` (skipping `.git`, `target`, and deleted containers). It runs the command with no shell in its own process group, applies a scrubbed `CARGO_*` environment with a persistent per-repo `CARGO_TARGET_DIR`, and bounds output and timeouts cleanly.

## Testing

```bash
cargo xtask ci                     # fmt, clippy -D warnings, TS build, tests, Lean (see CONTRIBUTING.md)
cargo test --workspace             # tests only (needs adapters/ts/dist: cd adapters/ts && npm ci && npm run build)
cargo test -p sace-sim --test it   # just the consolidated integration binary
```
