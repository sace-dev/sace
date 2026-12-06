# SACE Architecture

For full wire schemas and protocol rules, read [SACE-v2-spec.md](./SACE-v2-spec.md). For the 3-ring maintenance boundary (Ring 0 frozen substrate vs. Ring 1 language adapters vs. Ring 2 framework/runner surface), see [MAINTENANCE_SURFACE.md](./MAINTENANCE_SURFACE.md). For the `main`-first workflow, `[policy.branches]` enforcement, and local PR export, see [MAIN_FIRST_WORKFLOW.md](./MAIN_FIRST_WORKFLOW.md). This document summarizes how the running system fits together.

## Three-Layer Separation

```mermaid
flowchart TD
    Agents["AI agent swarm (direct HTTP SGP)"] --> SGP["Layer 1: sace-sgp (graph pipelines + stale warnings)"]
    SGP --> Core["Layer 1: sace-engine + sace-store-sqlite (MVCC DAG, 2PC, N-way merge, GC)"]
    Core --> DB["SqliteStore (WAL, O(k) deltas, FTS5 trigram, head_edges)"]
    Core --> Adapter["Layer 2: Pluggable LanguageAdapter (stdio JSON-RPC)"]
    Adapter --> TS["Adapter #1: adapters/ts (TypeScript 7 tsgo + tsc)"]
    Adapter --> Future["Future Adapters: Go, Python, Rust, JVM/CLR"]
    Core -. "commit events & CAS refs" .-> CI["Layer 3 (Parked): Optional CI / Verification Consumers"]
```

- **Layer 1 (`crates/sace-model`, `sace-engine`, `sace-store-sqlite`, `sace-adapter-stdio`, `sace-git`, `sace-sgp`; crate DAG in [`CRATE_ARCHITECTURE.md`](./CRATE_ARCHITECTURE.md)):** Owns immutable symbols, containers, dependency edges, handle-only transactions, two-phase commits, interactive `rebase_tx`, N-way causal merges, `[policy.branches]` enforcement, snapshot pinning, GC, and the SGP operation interface. Contains zero language-specific parsing or type rules.
- **Layer 2 (`adapters/`):** Implements the 7-method stdio JSON-RPC `LanguageAdapter` protocol (`import_repo`, `project_container`, `validate_scoped`, `impacted`, `compute_derived_writes`, `classify_compat`, plus parse/extract hooks). Any adapter satisfying the locality and reverse-impact axioms inherits the Lean 4 global soundness proofs.
- **Layer 3 (Parked):** Test selection, coverage maps, `green` ref promotion, and auto-revert policies sit outside the core.

## Core Data Model

- **Permanent `symbol_id`:** Assigned at creation and stable across renames and moves.
- **Split hashing:** `body_hash` hashes normalized body text only (invariant under renames and moves). `version_hash` hashes `body_hash` plus metadata (name, namespace, container, visibility, parent, contract, order rank).
- **Namespace-aware uniqueness:** Live symbols enforce uniqueness on `(container_id, parent_id, namespace, display_name)`. TypeScript `const Money` (`value`) and `interface Money` (`type`) coexist cleanly in the same container, and same-named members of distinct parents (e.g. `new` in two Rust `impl` blocks of one file) do not collide.
- **Containers:** Generic scopes holding ordered member IDs, intra-repo runtime `dep_order`, and language-agnostic `external_imports` (such as `node:fs`, npm packages, Go stdlib imports, or Python packages).
- **Causal provenance:** Each `SymbolVersion` records `body_commit`, `meta_commit`, and `last_commit` so N-way merges resolve causal dominance and orthogonal body/metadata edits cleanly.

## Concurrency and Synchronization

### Optimistic Two-Phase Commit
1. **Handle-only transaction (`begin_tx`):** Pins `base_snapshot_id` in `gc_pins` and allocates zero snapshot copies in RAM.
2. **Phase 1 (outside lock):** Loads only the dependency-closed container slice (`get_closure_snapshot`), computes derived writes and impacted dependents, and validates only `checked_set` through the adapter (`tsgo` warm overlay).
3. **Phase 2 (inside SQLite `IMMEDIATE` transaction):** Checks write conflicts, namespace collisions (`idx_hs_scope`), ordering-sensitive container changes, outgoing dependency faces of all Phase-1-checked symbols (including impacted callers), and incoming callers at `HEAD` (`idx_he_rev`). Retries Phase 1 up to `max_retries` on staleness, or rejects with actionable symbol diagnostics.
4. **Interactive `rebase_tx`:** Pins the new `HEAD` before releasing the old pin, keeps all staged writes, and reports symbol-level conflicts and fresh diagnostics.

### Warm Compiler Overlay (`adapters/ts`)
- `StdioAdapter` slices large snapshots to the transitive dependency closure before writing JSON over stdio.
- `validateScopedTsgo` maintains a warm scratch directory (`wsDir`) with symlinked `node_modules`, inherited `tsconfig.json` / `tsconfig.paths.json` options, and `rootDirs: [".", workspaceRoot]`.
- On each check, it writes only dirty containers, evicts stale files outside the slice (preventing stale shadowing), passes only target files to `tsgo`, fails closed on config or global errors, and maps diagnostics back to `symbol_id:line` through each container's `SymbolMap`.

## SQLite WAL Storage and Indexes

`SqliteStore` runs in WAL mode with `cache_size = -16384` (16 MiB bounded page cache), `mmap_size = 268435456` (256 MiB OS mmap), and `temp_store = MEMORY`.

| Table / Index | Purpose | Complexity |
|---|---|---|
| `symbol_blobs`, `container_blobs` | Content-addressed deduplicated objects | O(k) writes per commit |
| `snapshots`, `snapshot_sym_deltas`, `snapshot_ctr_deltas` | Base snapshots plus sparse O(k) delta chains | O(k) per commit |
| `head_symbols` + `idx_hs_ctr` + `idx_hs_scope` | Materialized `HEAD` symbols, container outlines, scope collisions | O(1) point lookups |
| `head_containers` + `idx_hc_path` | Materialized `HEAD` containers with B-tree prefix range scans | O(log N + matches) |
| `head_edges` + `idx_he_rev(ref, to_id, from_id)` | Covering reverse-dependency index for `callers` and Phase-2 impact | O(deg) |
| `head_symbols_fts` (SQLite FTS5 `trigram`) | Arbitrary substring symbol search | `< 1 ms` on 315k symbols |
| `gc_pins` | Active transaction and session snapshot pins | Protects open transactions |

During `gc_sweep()`, `SqliteStore` compacts synced delta `HEAD` snapshots in-place from `head_symbols` / `head_containers`, marks the reflexive-transitive delta-parent closure of all refs and pins, and deletes every unreachable snapshot and blob.

### Test Result Cache Sidecar

`SqliteStore` stores passing test results in a dedicated sibling SQLite WAL database (`<repo>.test-cache.db`, derived exclusively via `sace_store_sqlite::sidecar_path_for`), keeping cache writes, debounced LRU touches (`60s`), zstd-compressed stdout/stderr tails, and eviction off the main `<repo>.sace.db` write lock and WAL:

- **Schema & durability:** Runs with `journal_mode = WAL`, `synchronous = NORMAL`, `auto_vacuum = INCREMENTAL`, and `CHECK (exit_code = 0)` (`NoCachedFailure`). Opening a file-backed store performs a best-effort one-time migration of legacy `test_result_cache` rows out of `<repo>.sace.db` and fails open on corrupt or unwritable sidecar files so commits and test runs are never blocked.
- **Byte-budgeted LRU, TTL, and auto-sizing:** Evicts oldest LRU entries atomically whenever `stored_bytes > max_bytes` or `entries > max_entries` (default `100,000`), skips storing single entries larger than `max_bytes`, and expires entries untouched for more than 14 days (`ttl_ms = 14d`; `0` disables expiry). The byte budget auto-sizes to `5%` of available disk space clamped to `256 MiB`–`10 GiB` (fallback `1 GiB` when free space is unknown), overridable via `SACE_TEST_CACHE_MAX_BYTES`, `SACE_TEST_CACHE_MAX_ENTRIES`, and `SACE_TEST_CACHE_TTL_SECS`.
- **CLI & CI bundles:** `sace cache stats|clear|prune|export|import` inspects cache utilization, clears entries, triggers immediate TTL/budget pruning (`--max-bytes`, `--max-age`), and exports/imports passing entries as portable versioned zstd (`.zst`) CI bundles.

## Main-First Branch Policy & Formal Verification

SACE enforces its `main`-first workflow directly in `sace-engine` (`evaluate_branch_create`, `policy.main_first`) and `sace-server` via `[policy.branches]` in `sace.toml` (see [MAIN_FIRST_WORKFLOW.md](./MAIN_FIRST_WORKFLOW.md)). `Role::Commit` tokens are denied routine `create_branch` calls by default (`POLICY_DENIED`, HTTP `403`); opt-in agent branching and optional admin-reason checks validate against the typed `BranchReason` enum (`experiment`, `breaking_migration`, `release`, `quarantine`), while `list_branches` and `sace status` expose `reason` and `created_by` audit metadata.

Recent subsystems extend the formal verification catalog in [VERIFICATION.md](./VERIFICATION.md) with paired Quint models, unbounded Lean 4 proofs (zero `sorry`), and deterministic simulation tests:

| Subsystem | Quint Model (`models/`) | Lean 4 Proof (`proofs/`) | Runtime / DST Coverage |
| --- | --- | --- | --- |
| Test cache eviction & TTL | `models/test_cache_eviction.qnt` | `proofs/SACE/TestCache/Eviction.lean` | Sidecar byte-budget LRU, TTL expiry, oversized skip, `NoCachedFailure` |
| Test cache scale & L2 sharing | `models/test_cache_scale.qnt` | `proofs/SACE/TestCache/Scale.lean` | Single-flight coalescing, read-only fork L2 hits, partial batch split |
| Main-first branch policy | `models/branch_policy.qnt` | `proofs/SACE/BranchPolicy.lean` | `crates/sace-sim/tests/it/branch_policy_dst.rs` (`Role::Commit` denial, `BranchReason` gating, admin override, audit visibility) |
