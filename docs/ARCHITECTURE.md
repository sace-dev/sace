# SACE Architecture

For full wire schemas and protocol rules, read [SACE-v2-spec.md](./SACE-v2-spec.md). For the 3-ring maintenance boundary (Ring 0 frozen substrate vs. Ring 1 language adapters vs. Ring 2 framework/runner surface), see [MAINTENANCE_SURFACE.md](./MAINTENANCE_SURFACE.md). This document summarizes how the running system fits together.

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

- **Layer 1 (`crates/sace-model`, `sace-engine`, `sace-store-sqlite`, `sace-adapter-stdio`, `sace-git`, `sace-sgp`; crate DAG in [`CRATE_ARCHITECTURE.md`](./CRATE_ARCHITECTURE.md)):** Owns immutable symbols, containers, dependency edges, handle-only transactions, two-phase commits, interactive `rebase_tx`, N-way causal merges, snapshot pinning, GC, and the SGP operation interface. Contains zero language-specific parsing or type rules.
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
