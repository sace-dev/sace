# SACE v3 — Symbol-Addressed Code Engine

**Status:** v3.0 — language-agnostic core specification under formal validation; **no production code until Quint models and Lean 4 proofs pass** · 2026-11-28
**Supersedes:** v2.1 (which drifted into TypeScript-only core assumptions and an embedded CI/testing layer)

---

## 0. Goals, Principles & Boundaries

### What we are building
SACE is a **language-agnostic, symbol-addressed code DAG** — S3-style content-addressed object storage with MVCC, built so **swarms of AI agents** can read, edit, commit, and merge concurrently across **any codebase and language**.

- **Graph is the only source of truth.** Every function, method, class, struct, interface, trait, type, constant, and initializer is an immutable, content-addressed object with a permanent `symbol_id`.
- **Files are one-way build artifacts.** Projection emits standard source files + source maps strictly in one direction for compilers, runtimes, IDEs, and Git export. Two-way file sync is permanently out of scope.
- **Language-agnostic core, pluggable language adapters.** The core DAG, concurrency protocol, N-way merge engine, and agent SGP API know nothing about TypeScript, Go, Python, or Rust. Language rules live behind a formal **`LanguageAdapter`** interface. Cross-language boundaries (e.g., Go API + TS client) connect through shared contract nodes (Protobuf, OpenAPI, GraphQL, etc.).
- **Verification / CI is an optional layer on top.** The core exposes exact facts (changed symbols, dependency edges, named CAS refs) and enforces adapter-level static/structural validity at commit time. Test selection, coverage maps, `green` refs, and auto-revert policies are parked as optional consumers built *on top of* the core (§9).
- **Formal-first discipline.** No production implementation until the core protocols pass fast, exhaustive **Quint** model checks and unbounded **Lean 4** proofs parameterized over an abstract `LanguageAdapter`. Production implementation will use a deterministic-by-construction **Rust core** verified with DST (`madsim`/`turmoil`), property tests, and model-based trace replay (§8).

### Core Invariant (Honest Statement)
The cost of validating, committing, and reasoning about a change scales with **the semantic surface area of the change** (the modified symbols plus their affected dependents according to the language adapter) — never with total repository size. A breaking change to a widely used symbol is still O(dependents); SACE makes that set exact and surfaces it in seconds.

### Mental Model: Object Storage for Code

| Object Storage (S3) | SACE |
|---|---|
| Bucket | Repository |
| Object key | `symbol_id` (permanent, opaque, never reused) |
| Object version / ETag | `version_hash` (content address of full symbol record: body + metadata) |
| Semantic content hash | `body_hash` (canonical body only; invariant across renames/moves) |
| Namespace / prefix | `container_id` (module, package, crate, class — adapter-defined) |
| Immutable point-in-time listing | **Snapshot** (Merkle HAMT `symbol_id → version_hash` + `container_id → container_hash`) |
| Conditional PUT (`If-Match`) | Optimistic two-phase commit validated against read set & scope claims |

---

## 1. Three-Layer Architecture

```
  Agents (1..N)                        External CI / Verification (Optional, §9)
      │  SGP                                     ▲  graph facts, refs, edges
      ▼                                          │
┌─────────────────────────────────────────────────────────────────────────┐
│ LAYER 1: LANGUAGE-AGNOSTIC CORE (Rust, deterministic-by-construction)  │
│  • Content-addressed MVCC DAG (symbols, containers, snapshots, commits)│
│  • Optimistic 2-phase commit + interactive rebase_tx                   │
│  • N-way causal branch merge (N ≥ 2)                                   │
│  • Agent SGP API + piggybacked stale warnings + advisory reservations  │
│  • Snapshot pinning & offline GC                                       │
└───────────────────┬─────────────────────────────────┬──────────────────┘
                    │ LanguageAdapter interface (§3)  │ One-way projection
                    ▼                                 ▼
┌─────────────────────────────────────────┐   ┌──────────────────────────┐
│ LAYER 2: PLUGGABLE LANGUAGE ADAPTERS    │   │ PROJECTION + SOURCE MAPS │
│  • Adapter #1 (MVP): TypeScript         │   │  • Deterministic files   │
│  • Subsequent: JS, Go, Python, JVM/CLR  │   │  • SymbolMap (file:line  │
│  • Cross-language contract nodes        │   │    → symbol_id:line)     │
│    (Protobuf, OpenAPI, JSON Schema)     │   │  • One-way Git export    │
└─────────────────────────────────────────┘   └──────────────────────────┘
```

---

## 2. Core Data Model (Language-Agnostic)

All stored objects are immutable and content-addressed unless marked *(mutable ref)*.

### 2.1 SymbolVersion

```jsonc
{
  "version_hash": "sha256:…",      // hash of ENTIRE record (snapshots point here)
  "body_hash": "sha256:…",         // hash of canonical normalized body ONLY (renames/moves keep this)
  "symbol_id": "sym_8f3a9c21",     // permanent identity; never reused even after deletion
  "language": "typescript",        // identifies owning LanguageAdapter
  "kind": "function",              // adapter-defined kind (function | method | class | struct | trait | impl | type | const | initializer | …)
  "display_name": "calculateTax",  // metadata (in version_hash, excluded from body_hash)
  "namespace": "value",            // adapter-defined namespace within container (e.g. value | type | both | overload_sig)
  "container_id": "ctr_billing",   // owning scope/container (module, package, class, etc.)
  "parent_id": null,               // optional structural parent (e.g. class/trait/impl owner)
  "visibility": "exported",        // adapter-defined (exported | package | private | internal)
  "body": "<canonical AST/IR>",    // non-local references encoded as symbol_ids, never raw names or paths
  "doc": "/** … */",               // metadata
  "contract_ref": "sha256:…",      // → Contract object (extracted by adapter)
  "refs": [                        // outgoing typed edges derived by adapter
    { "to": "sym_11aa", "kind": "calls" },
    { "to": "ext_zod_object", "kind": "type_ref" }
  ]
}
```

**Three strictly separate identities:**
- **`symbol_id`**: *which entity* this is. Survives edits, renames, and moves. Never reused after deletion (deleted symbols become tombstones in snapshots).
- **`body_hash`**: *what the body computes*. Invariant under renames, moves, and ordinary comment/whitespace edits. External references inside the canonical body are `symbol_id`s, so renaming or moving a callee never changes any caller's `body_hash`.
- **`version_hash`**: *this exact revision* (body + all metadata). Snapshots point to `version_hash`, so renames, moves, and doc updates are real, auditable history events.

### 2.2 Container (Generic Scope Unit)

Instead of hardcoding ESM files, the core stores generic **Containers** whose semantics are owned by the adapter:
- In TypeScript/JS/Python: a module/file.
- In Go: a package (directory), with file projection grouping as metadata.
- In Rust: a module/crate item tree.
- In Java/C#: a package/namespace or top-level class unit.

```jsonc
{
  "container_hash": "sha256:…",
  "container_id": "ctr_billing_tax",
  "language": "typescript",
  "kind": "module",                          // adapter-defined (module | package | crate | namespace | ambient)
  "path_meta": "src/billing/tax.ts",         // projection metadata; renaming path = metadata change
  "members": ["sym_a", "sym_b", "sym_init"], // explicit evaluation/emission order (when language cares)
  "exports": [                               // explicit export/re-export table
    { "export_name": "calculateTax", "namespace": "value", "symbol_id": "sym_a" }
  ],
  "dep_order": [                             // optional ordered runtime init dependencies (e.g. ESM imports, Go init)
    { "container_id": "ctr_polyfills", "side_effect_only": true },
    { "container_id": "ctr_money", "side_effect_only": false }
  ],
  "ordering_sensitive": true                 // adapter flag: whether reordering members/dep_order affects validity
}
```

### 2.3 Typed Dependency Edges

Edges point strictly to `symbol_id`s (or `contract_node_id`s), never to file paths:
- `calls` / `references` / `type_ref` / `instantiates` — direct code dependencies.
- `child_of` / `member_of` — structural ownership (e.g., class ↔ method, struct ↔ field, trait ↔ method).
- `implements` / `extends` / `trait_impl` — structural/nominal/implicit subtyping edges (e.g., Go implicit interface satisfaction, Rust `impl Trait for Type`, TS/Java `implements`).
- `derives_contract` — intra-scope inference dependency (when changing non-exported `a` can alter the inferred contract of `b`).
- `cross_lang_contract` — link from a symbol in Adapter A to a shared `CrossLangContractNode` consumed by Adapter B.
- `unresolved` — dynamic dispatch, `eval`, reflection, computed imports (explicitly marked; never silently ignored).

### 2.4 Contract & Cross-Language Contract Nodes

```jsonc
// Contract (opaque payload interpreted by adapter)
{
  "contract_hash": "sha256:…",
  "language": "typescript",
  "surface": "<adapter canonical contract representation>",
  "compatibility_mode": "static_sound" // static_sound | static_partial | dynamic_observed
}

// CrossLangContractNode (bridges multiple adapters)
{
  "symbol_id": "xcontract_billing_v1",
  "kind": "cross_lang_contract",
  "schema_format": "protobuf",         // protobuf | openapi | graphql | json_schema
  "contract_hash": "sha256:…",
  "schema_payload": "<canonical schema>",
  "providers": ["sym_go_handler_1"],
  "consumers": ["sym_ts_client_4"]
}
```

A `CrossLangContractNode` behaves like any other symbol in the DAG: when a Go service changes an RPC schema, Phase 1/2 impact analysis immediately flags every TypeScript/Python/Java client symbol connected via `cross_lang_contract` edges — catching cross-service breakage atomically at commit time.

### 2.5 External Symbols
Third-party packages (npm, Go modules, PyPI, Maven, Cargo crates) stay external files; each referenced external export is represented as an immutable `ExternalNode` (`ext_…`) with its extracted contract. Upgrading a dependency updates those `ExternalNode` contracts and flows through the normal impact path.

### 2.6 Snapshots, Multi-Parent Commits, Refs

```jsonc
// Snapshot (immutable Merkle HAMT)
{
  "snapshot_id": "sha256:<root>",
  "symbols": { "sym_…": "sha256:<version_hash>", … },
  "containers": { "ctr_…": "sha256:<container_hash>", … }
}

// Commit (immutable; supports 1-parent normal commits AND N-parent N-way merges)
{
  "commit_id": "sha256:…",
  "parents": ["commit_p1", "commit_p2", …], // length 1 for normal commit, N ≥ 2 for N-way merge
  "snapshot_id": "sha256:<root>",
  "tx": { "agent_id": "…", "base_snapshot": "…", "write_set": [...] }
}

// Ref (mutable, CAS-only)
{ "name": "main", "commit_id": "sha256:…" }
```

---

## 3. The `LanguageAdapter` Contract

Every language is plugged into the core by implementing one formal interface. This interface is also the **exact axiom boundary** used in our Lean 4 proofs (§8).

### 3.1 Adapter Operations (7 Responsibilities)

| # | Operation | Input → Output |
|---|---|---|
| 1 | `parse_symbol` | `(text, target_kind, container_ctx) → CanonicalAST \| SyntaxError` (fast gate; e.g., Tree-sitter) |
| 2 | `resolve_and_extract` | `(ast, snapshot, container) → { refs, namespace, locals, scope_claims, derived_edges }` |
| 3 | `extract_contract` | `(symbol, snapshot) → { contract, derived_contract_updates }` (includes intra-scope inference fixpoint if language allows local inference) |
| 4 | `classify_compat` | `(old_contract, new_contract, caller_sites) → identical \| compatible \| breaking \| unknown` |
| 5 | `validate_overlay` | `(snapshot, overlay_writes, impacted_symbols, impacted_containers) → Ok \| Diagnostics[]` (ground-truth scoped type/scope/order check) |
| 6 | `project_container` | `(snapshot, container_id) → { files: Map<path, bytes>, maps: Map<path, SymbolMap> }` (pure, deterministic) |
| 7 | `import_repo` | `(project_root) → InitialSnapshot` (one-time ingestion with round-trip oracle) |

### 3.2 Adapter Axioms & Soundness Guarantees

The core separates **unconditional core guarantees** (which hold for *every* language, including dynamic ones) from **adapter-conditional soundness**:

- **Unconditional Core Guarantees (all adapters — static or dynamic):**
  1. **Snapshot immutability** — snapshots never mutate; open transactions read consistent states.
  2. **No lost updates** — two concurrent commits writing the same `symbol_id` from the same base can never both land without rebasing/merging.
  3. **Scope / namespace uniqueness** — no committed snapshot violates `(container_id, namespace, display_name)` or export uniqueness.
  4. **Resolved referential integrity** — no committed snapshot contains a resolved edge pointing to a deleted/non-existent `symbol_id`.
  5. **Exact staleness detection** — Phase 2 detects any change to read dependencies, incoming dependents of changed faces, derived contract updates, or sensitive container orderings.
  6. **Deterministic, order-independent N-way merge** — merging branches `B_1 … B_N` yields the same merged state or conflict set regardless of branch ordering.

- **Adapter-Conditional Global Soundness:**
  If an adapter satisfies **Locality** (whether symbol `x` is valid in snapshot `S` depends only on `x`, `x`'s container/scope, `x`'s outgoing resolved dependencies' public faces, and `x`'s structural children/parents) and **Exact Reverse-Impact** (every symbol whose validity can be invalidated by changing `s` is returned in `impacted(S, s)`), then **Phase 1 scoped checking + Phase 2 validation guarantees global validity of `HEAD` without ever checking the whole repository.**

  For dynamic/partial adapters (JS, Python, reflection-heavy JVM/CLR), `validate_overlay` validates all statically known edges/syntax/scopes, while `unresolved` edges are surfaced explicitly so optional downstream verification layers (§9) know what cannot be statically guaranteed.

### 3.3 Language Adapter Roadmap (TypeScript is Adapter #1, NOT the Core)

| Priority | Adapter | Container unit | Namespace model | Checker / Resolver | Special adapter rules |
|---|---|---|---|---|---|
| **1 (MVP)** | **TypeScript** | ESM module | `value` vs `type` (separate! Allows `const User` + `type User`) | TS Compiler API (or TS 7 native) | `isolatedDeclarations` on exports; intra-module inference fixpoint for non-exports; class methods as `child_of` symbols; `dep_order` for ESM init; cross-module auto-aliasing vs same-module shadowing |
| **2** | **JavaScript** | ESM/CJS module | `value` | TS checker (`checkJs`) + runtime trace edges | `compatibility_mode = dynamic_observed`; unresolved edges flagged |
| **3** | **Go** | Package (dir) | Package-wide single namespace | `gopls` / `go/types` | Implicit `implements` edges; `init()` & package-var ordering; build tags |
| **4** | **Python** | Module | Module `value` | `pyright` / `ruff` + runtime traces | Top-level init order; dynamic dispatch marked `unresolved` |
| **5** | **Java / Kotlin / C#** | Package + Class | Method overload signature in `namespace` | JDT / Roslyn | Public class-per-file projection rule; reflection/DI marked `unresolved` |
| **6** | **Rust** (later) | Crate / `mod` | `value` / `type` / `macro` | `rust-analyzer` / `cargo check` | Trait `impl` nodes; macro invocations stored as source, expansions derived |

---

## 4. Agent API (SGP Server)

Agents read and write **plain source text in the target symbol's language**. They never manipulate raw AST JSON.

- **Design rule:** Reads may show container outlines or full container views; **writes are always symbol- or container-op-scoped**. No tool accepts whole-file text edits (which would reintroduce heuristic identity matching).
- **Plain request/response SGP.** Clients submit graph pipelines over HTTP. See [SGP.md](./SGP.md) for the wire format.
- **Containers sit below the API by default.** Agents never author import blocks; the projection engine derives imports from resolved `refs`.
- **Every rejection teaches.** Rejections name exact `symbol_id`s, diffs, and actionable next steps.

### 4.1 Read Tools

| Tool | Returns |
|---|---|
| `head(ref="main")` | `commit_id`, `snapshot_id` |
| `search_symbols(query, snapshot?)` | Matching `symbol_id`s with language, kind, container path, signature |
| `grep_graph(regex, scope?, snapshot?)` | Regex over rendered symbol text, grouped by `symbol_id` |
| `read_symbol(symbol_id, snapshot?)` | **Context pack**: symbol source, 1-hop dependency contracts, sibling container outline, similar symbols, caller count, active reservations/intents |
| `read_symbols(symbol_ids, snapshot?)` | Batched `read_symbol` with deduplicated dependency contracts |
| `read_container(container_id, snapshot?, bodies=false)` | Outline by default (`// @sym sym_…`); full rendered text if `bodies=true` |
| `preview_change(symbol_id, new_text, snapshot?)` | Dry-run contract diff + impacted dependents list (writes nothing) |
| `list_containers(prefix?, snapshot?)` | Container paths and member counts |
| `callers(symbol_id, snapshot?)` | Incoming dependency edges (by edge kind) with contracts |
| `resolve_location(file, line, col)` | `symbol_id`, `version_hash`, line within symbol (via `SymbolMap`) |
| `changes_since(snapshot)` | Commits since `snapshot` touching the session's read set |

### 4.2 Write, Transaction & Merge Tools

| Tool | Effect |
|---|---|
| `begin_tx(ref="main" \| snapshot?)` | Starts transaction `tx_id` pinned to a base snapshot (registers a GC pin, §5.6) |
| `write_symbol(tx, symbol_id, text)` | Stage replacement body/declaration; returns **advisory diagnostics** against `tx.base + tx.writes` (never rejects) |
| `replace_in_symbol(tx, symbol_id, old, new, occurrence?)` | Scoped exact string replace inside one symbol's rendered text |
| `batch_write(tx, ops[])` | Atomic staging of multiple symbol writes/creates |
| `create_symbol(tx, text, language, near?, container_id?, after?)` | Create new symbol; server places near `near` or most-referenced container if `container_id` omitted |
| `delete_symbol(tx, symbol_id)` | Stage deletion (tombstone); commit requires no remaining resolved incoming references |
| `rename_symbol(tx, symbol_id, new_name)` | Updates `version_hash` only (`body_hash` unchanged); checks namespace collisions & same-scope shadowing |
| `move_symbol(tx, symbol_id, target_container_id, after?)` | Moves symbol between containers; checks visibility, namespace collisions, and ordering |
| `reorder_container(tx, container_id, member_id, after?)` | Explicit order update within an order-sensitive container |
| **`rebase_tx(tx, target_snapshot?)`** | **Advances `tx.base` to `HEAD` (or `target_snapshot`) without discarding staged writes.** Keeps all non-conflicting writes; returns exact symbol-level conflicts (if another commit modified a symbol in `tx.writes`) + refreshed contract diffs for dependencies. Solves the warning-adaptation deadlock (§4.3) |
| `reserve(symbol_ids, ttl_s, intent?)` | Advisory reservation with human/agent-readable intent (never required for correctness) |
| `commit(tx)` | Runs the two-phase commit pipeline (§5.3) |
| `abort(tx)` | Discards `tx` and releases its snapshot pin |
| **`merge_branches(refs_or_commits[], target_ref, resolutions?)`** | **N-way causal DAG merge (`N ≥ 2` branches, §5.5).** Returns either the new N-parent merge commit or the exact per-symbol / ordering / semantic conflict set |

### 4.3 Piggybacked Invalidation (Fixed Seam with `rebase_tx`)

On every SGP request, the server compares the session's read set against `HEAD` of the session's ref and prepends at most `N` (default 10) stale items + `+K more — call changes_since()`.
- **Delivery invariant:** The session's recorded cursor advances **only for items shown in full**, never for overflow items counted in `+K more`. Runs on **every** request including reads.
- **Adapting an open transaction cleanly:** When a warning reports that a dependency of an open `tx` changed on `HEAD`, the agent calls **`rebase_tx(tx)`** first. `rebase_tx` advances `tx.base` to `HEAD`, so subsequent `write_symbol` advisory diagnostics and Phase 1 `commit(tx)` validate directly against the new `HEAD` instead of rejecting against the stale base.

---

## 5. Concurrency, Commit Protocol & N-Way Merge

### 5.1 Read Set, Write Set & Public Face

Every symbol has a **public face** (`face(s)`):
```
face(s) = { alive, display_name, namespace, container_id, parent_id, visibility, contract_hash }
```
A transaction `tx` tracks:
- **`base`**: base snapshot (and GC pin).
- **`writes`**: staged symbol versions (edits, creates, deletes, renames, moves) and container updates.
- **`derived_writes`**: intra-scope derived contract updates computed by the adapter (e.g., non-exported inferred signatures that changed because of `tx.writes`).
- **`scope_claims`**: all `(container_id, namespace, display_name)` and `(container_id, namespace, export_name)` introduced or moved by `tx`.
- **`order_touched`**: containers whose `members` or `dep_order` were modified (or whose symbols were created/moved/deleted) when `ordering_sensitive == true`.

### 5.2 Two-Phase Commit Pipeline

```
Phase 1 — outside the lock, against check_snapshot (initially tx.base; parallel across agents)
  1. Syntax gate        adapter.parse_symbol per staged write
  2. Resolve            adapter.resolve_and_extract → symbol_ids, refs, scope_claims, locals
  3. Contracts          adapter.extract_contract → contracts + intra-scope derived_contract_updates
  4. Impact set         all symbols in (writes ∪ derived_writes) PLUS every symbol returned by
                        adapter.impacted(check_snapshot, s) for every s whose face changed
                        (covers direct callers, structural parents/children, implicit impls,
                        and cross-language contract consumers)
  5. Scoped validate    adapter.validate_overlay(check_snapshot, writes, impacted, order_touched)
                        Checks: local validity, impacted dependents, namespace uniqueness,
                        shadowing rules, and container evaluation order.
                        If invalid → REJECT with exact diagnostics & suggested fixes.

Phase 2 — inside single-writer critical section (milliseconds; pure version/face checks)
  6. Validate against HEAD:
     a. Write conflict: any s ∈ writes has HEAD[s].ver ≠ tx.base[s].ver
                        → REJECT (CONFLICT, return both versions; agent may rebase_tx)
     b. Derived conflict: any s ∈ derived_writes has HEAD[s].ver ≠ check_snapshot[s].ver
                        → STALE (needs re-check on HEAD)
     c. Scope collision: any claim in scope_claims collides with a live symbol/export in HEAD
                         not overwritten by tx.writes
                        → REJECT (NAME_TAKEN, naming colliding symbol_id)
     d. Order conflict: for any container c ∈ order_touched (or any ordering-sensitive container
                        of a written or Phase-1-checked symbol), if HEAD[c].order_ver ≠ check_snapshot[c].order_ver
                        → STALE (cannot blindly re-apply under lock without re-checking order!)
     e. Outgoing dependency staleness: any resolved dependency d referenced by any s ∈ writes
                        OR by any Phase-1-checked impacted dependent dep has
                        face(HEAD[d]) ≠ face(check_snapshot[d]) or orderRank changed
                        → STALE (Lean 4 proof finding: prevents multi-dependency interaction skew
                        such as `combine(f(), k())` where `f` and `k` narrow concurrently)
     f. Incoming dependent staleness: for any s ∈ (writes ∪ derived_writes) whose face changed,
                        any dependent dep ∈ adapter.impacted(HEAD, s) has
                        HEAD[dep].ver ≠ check_snapshot[dep].ver (covers both edited and newly created dependents!)
                        → STALE
     g. Placement stability: if create_symbol used server auto-placement, pin the chosen
                        container_id before Phase 2; if that container was deleted at HEAD
                        → STALE (re-place and re-check in Phase 1).

     If STALE:
       If retries < MAX_RETRIES:
         RELEASE lock, set check_snapshot := HEAD, retries += 1, re-run Phase 1 (steps 3–5).
       Else:
         REJECT (TOO_MANY_RETRIES, with diff; agent may rebase_tx).
     If valid:
       Write new objects, build new Snapshot root, CAS target ref, release lock & tx pin.
```

**Why Phase 2 never skips re-checking on "compatible" changes or order changes:**
1. A "compatible" signature change can still break callers (e.g., exhaustive switches, callback variance, inferred variable reassignment). Compatibility is only a classification/advisory signal; ground truth is always `adapter.validate_overlay` on the snapshot committed onto.
2. Re-applying a positional insert into an order-sensitive container under the lock without re-checking can silently break initialization order (TDZ, `extends` order, Go `init()`). Marking it `STALE` forces a fast Phase 1 re-check on `HEAD` outside the lock.

### 5.3 Interactive `rebase_tx` Semantics

When an agent calls `rebase_tx(tx, target = HEAD)`:
1. For every `s ∈ tx.writes`:
   - If `target[s].ver == tx.base[s].ver`: keep `tx.writes[s]` cleanly.
   - If `target[s].ver != tx.base[s].ver`: mark `s` as a **rebase conflict** (returning `tx.base[s]`, `target[s]`, and `tx.writes[s]`) without losing the agent's other staged writes.
2. Advance `tx.base := target` (and move the GC pin to `target`).
3. Re-run advisory diagnostics for all non-conflicting staged writes against the new `tx.base`, returning fresh contract diffs for any changed dependencies.

This eliminates the v2.1 deadlock where adapting to a piggybacked warning caused Phase 1 to reject against the stale base.

### 5.4 N-Way Branch Merge (`N ≥ 2` Branches)

SACE supports native **N-way causal merge** over any set of branches `B_1, B_2, …, B_N` (`N ≥ 2`, e.g., 3-way, 5-way, or 20-way swarm fan-in), producing a single N-parent merge commit:

1. **Per-symbol causal dominance (handles arbitrary N and criss-cross DAGs):**
   - For each `symbol_id` `s`, collect the set of versions `V(s) = { B_i[s] | i ∈ 1..N }` (where "absent" is version `⊥` and "deleted" is a tombstone with its own commit ancestry).
   - Remove every version `v ∈ V(s)` that is **strictly causally dominated** by another version `w ∈ V(s)` (i.e., `v` is an ancestor of `w` in the commit DAG along `s`'s history — meaning the branch carrying `w` already absorbed `v`).
   - Let `M(s)` be the remaining set of **causally maximal** versions:
     - **`|M(s)| == 1`**: unique winner → take it! (Covers: unchanged everywhere, changed on 1 branch, changed identically on K branches, or absorbed via earlier partial merges.)
     - **`|M(s)| ≥ 2`**:
       - **Orthogonal body/metadata merge (optional, clean):** If `body_hash` changed on at most one causal lineage and metadata (`display_name`, `container_id`, `doc`) changed on another disjoint lineage, synthesize the combined record (still checked in step 3!).
       - Otherwise → **per-symbol structural conflict** returning `M(s)` + common ancestor(s). Only that symbol needs resolution; all other symbols merge cleanly.

2. **Per-container N-way ordering merge (commutative):**
   - Container membership is derived from the merged symbols' `container_id`s.
   - For ordering-sensitive containers, relative order constraints from each branch (relative to the causal base) are merged as a partial order:
     - Concurrent inserts after the same anchor are ordered deterministically by `(symbol_id)` (fully commutative and associative!).
     - Conflicting explicit moves of the same member, or a cycle in relative order constraints across branches → **container ordering conflict**.

3. **Whole-merge semantic validation (catches cross-branch skew across all N branches):**
   - Apply the merged symbols + containers + any agent-supplied conflict resolutions as a single atomic overlay on top of the target ref.
   - Run the full **Phase 1 + Phase 2 commit pipeline (§5.2)** across all touched symbols and their impacted dependents.
   - This catches every cross-branch semantic conflict across all `N` branches simultaneously (e.g., Branch 1 changes `f`'s contract, Branch 2 calls `f`, Branch 4 and Branch 5 create colliding names, Branch 3 introduces a shadowing local).

4. **Algebraic properties guaranteed for arbitrary `N ≥ 2`:**
   - **Order independence (Commutativity):** Permuting `[B_1, …, B_N]` produces the exact same merged snapshot or exact same conflict set.
   - **Idempotence:** Adding a duplicate branch or an ancestor of an already-included branch never changes the result.
   - **Equivalence to sequential merges (when conflict-free):** An N-way merge of mutually non-conflicting branches yields the same snapshot as folding pairwise merges in any order.
   - **Soundness:** A committed N-way merge satisfies all core invariants and (for sound adapters) global validity.

### 5.5 Snapshot Pinning & Offline Garbage Collection

Because `objects` is append-only and offline mark-and-sweep GC reclaims unreachable objects:
- **GC roots** = `{ all Refs } ∪ { retained commit history policy } ∪ { all active tx.base pins } ∪ { active session read-set pins (with TTL) }`.
- Opening a transaction atomically records a pin on `tx.base`; `rebase_tx` atomically adds the new pin before releasing the old one; `commit`/`abort`/TTL expiry releases the pin.
- **Invariant:** No live transaction or active session can ever observe a missing object due to concurrent GC.

---

## 6. One-Way Projection, Source Maps & Git Export

Each `LanguageAdapter` implements pure, deterministic `project_container(snapshot, container_id)`:
- **Deterministic & pure:** Same `snapshot_id` always emits byte-identical output; never reads clock or filesystem.
- **Derived imports:** Generated from `refs` and `dep_order`; never hand-edited.
- **SymbolMap totality:** Every emitted byte maps to either `(symbol_id, version_hash, body_hash, line_offset)` or `(container_id, "generated")`.
- **Closing the loop:** Compiler diagnostics, runtime stack traces, and external tool errors map via `SymbolMap` back to `symbol_id:line` before returning to agents.
- **Git export:** One-way publication of any snapshot/ref to a standard Git commit with trailer `SACE-Snapshot: <id>` — zero lock-in escape hatch and normal human PR review.

---

## 7. Storage Schema (SQLite MVP)

```sql
-- Immutable content-addressed objects (symbol versions, contracts, containers, HAMT nodes, commits)
CREATE TABLE objects (hash TEXT PRIMARY KEY, kind TEXT NOT NULL, payload BLOB NOT NULL);
CREATE TABLE refs    (name TEXT PRIMARY KEY, commit_id TEXT NOT NULL); -- CAS only

-- Active GC pins for open transactions and sessions
CREATE TABLE gc_pins (pin_id TEXT PRIMARY KEY, snapshot_id TEXT NOT NULL, expires_at INTEGER NOT NULL);

-- Rebuildable materialized HEAD caches (never authoritative)
CREATE TABLE head_symbols (
  ref TEXT, symbol_id TEXT, version_hash TEXT, body_hash TEXT,
  contract_hash TEXT, container_id TEXT, parent_id TEXT,
  namespace TEXT, display_name TEXT, language TEXT,
  PRIMARY KEY (ref, symbol_id)
);
-- Namespace-aware uniqueness (supports TS value+type pairs, Java overloads, Rust namespaces, etc.)
CREATE UNIQUE INDEX head_names ON head_symbols(ref, container_id, namespace, display_name);

CREATE TABLE head_edges (ref TEXT, from_id TEXT, to_id TEXT, kind TEXT);
CREATE INDEX head_edges_rev ON head_edges(ref, to_id);

CREATE TABLE reservations (symbol_id TEXT PRIMARY KEY, agent_id TEXT, intent TEXT, expires_at INTEGER);
```

SQLite runs in WAL mode: readers never block; single-writer lock is held only during Phase 2 (~1–5 ms).

---

## 8. Formal Verification Plan & Model Status

**Rule:** No production code until Layer 1 (Quint + Lean 4) passes.

### 8.1 Modeling Discipline (Fast, Focused, Faithful)
- Keep Quint state representations minimal (no ghost history sets in invariant runs; compact read sets) so exhaustive TLC runs finish in **seconds to ~1–2 minutes**, never 30-minute slogs.
- Pair exhaustive TLC (small N) with high-N `quint run` simulation (5–10 agents/branches) and planted-bug mutation checks (every guard must have a planted bug that breaks an invariant).
- Once the Quint models settle, prove the unbounded theorems in **Lean 4** parameterized over an abstract `LanguageAdapter` typeclass (arbitrary N agents, arbitrary N branches, arbitrary graph size, any adapter obeying the §3.2 axioms).

### 8.2 Model Status

Run the entire core suite with `./models/check.sh all` (~4.5 minutes total, 56/56 checks passing).

| # | Model | File | Covers | Status |
|---|---|---|---|---|
| 1 | **Core Commit Protocol (v2)** | `models/commit.qnt` | Language-agnostic 2-phase commit, containers & `move_symbol`, multi-namespace uniqueness (`val`/`typ`), ≥2 creatable symbols (real create-vs-create name skew), interactive `rebase_tx`, structural parent/child + intra-scope derived contracts, container ordering, and sound vs. dynamic adapter modes | **PASS (21/21 checks)**: `realSound` 355k states (12s), `realDynamic` 510k states (14s), `simLarge` 4-agent 10k traces (5s), 12/12 planted bugs caught, 6/6 observations reached |
| 2 | **N-Way Branch Merge** | `models/merge.qnt` | Arbitrary N-way causal DAG merge (including criss-cross history), orthogonal body/metadata merge, cross-branch semantic validation, order-independence, idempotence, and dominance | **PASS (8/8 checks, 20s)**: `real3` 6.5k states (4s), `sim6` 6-way 10k traces (5s), 3/3 planted bugs caught, 3/3 observations reached |
| 3 | **Snapshot Pinning & GC** | `models/gc.qnt` | §5.5 concurrent offline mark-and-sweep GC vs. open transactions, two-step `rebase_tx` pinning, named refs and guarded `delete_ref` / `delete_branch` (#27) | **PASS (8/8 checks)**: `real` 234,160 states (4s), 4/4 planted bugs caught (incl. `bugDeleteRefWithOpenTx`, `bugDeleteMain`), deleted-branch reclamation verified |
| 4 | **Piggybacked Warnings** | `models/warnings.qnt` | §4.3 overflow cursor delivery, no silent staleness, no duplicates | **PASS (4/4 checks, 43s)**: `real` 762k states (32s), 3/3 planted bugs caught |
| 5 | **Memory Efficiency & Bounded RAM** | `models/memory.qnt` | Bounded LRU snapshot cache, handle-only transactions (no full-snapshot cloning), O(k) content-addressed incremental blob storage, safe cache eviction durability, and exact GC blob+pin reclamation | **PASS (6/6 checks, 18s)**: `real` exhaustive 12,576 states (4s), 4/4 planted bugs caught (`bugUnboundedCache`, `bugCloneFullSnapshot`, `bugCopyAllBlobs`, `bugLeakPinOnAbort`), GC reclamation verified |
| 6 | **Careful Synchronization** | `models/sync.qnt` | Scoped dependency-closure slicing, warm compiler overlay (`wsDir` overlaying `workspaceRoot`) coherence & stale eviction, concurrent overlay mutual exclusion (no torn reads), fail-closed compiler error handling, and atomic pinned snapshot export | **PASS (7/7 checks, 22s)**: `sync_real` exhaustive 104,698 states (4s), 5/5 planted bugs caught (`under_slice`, `stale_shadow`, `unlocked_race`, `fail_open`, `torn_export`), clean sync verified |
| 7 | **O(k) Delta Snapshots & HEAD Indexes** | `models/delta.qnt` | Persistent delta-snapshot chain equivalence, atomic `head_symbols` & reverse `head_edges` coherence, in-place base compaction, and delta-parent-closure GC safety | **PASS (8/8 checks)**: `delta_real` exhaustive 683,720 states (5s), 5/5 planted bugs caught (`stale_head_idx`, `stale_edges`, `gc_parent`, `wrong_order`, `delete_ref_purge`), GC and deleted-branch reclamation verified |
| 8 | **Lean 4 Unbounded Proofs** | `proofs/SACE/` (`lake build`) | Arbitrary N agents, arbitrary N branches, arbitrary graph size, parameterized over `LanguageAdapter` axioms: `commit_preserves_fullValid`, `commit_preserves_coreValid`, `commit_no_lost_updates`, `commit_no_spurious_rejection`, `mergeN_set_invariant`, `mergeOneSym_ancestor_idempotent`, `mergeOneSym_dominance_unique`, `mergeN_sound`, `mergeN_no_silent_body_overwrite`, `gc_noDanglingRef`, `gc_noDanglingTxBase`, `rename_preserves_body`, `move_preserves_body`, `ram_strictly_bounded`, `incremental_storage_bound`, `cache_eviction_preserves_durability`, `no_pin_leak_and_exact_gc`, `warm_overlay_exact_coherence`, `slice_validation_equiv`, `acquire_preserves_mutex`, `locked_overlay_no_torn_read`, `compiler_fail_closed`, `pinned_export_atomic_snapshot`, `delta_chain_equiv_full`, `head_index_coherent`, `reverse_edge_index_coherent`, `delta_gc_closure_preserves_chain`, `delta_commit_storage_o_k` | **PASS (zero `sorry`, 18 build jobs, 3s)** |
| — | *(Parked)* `green` ref CI policy | `models/parked/green.qnt` | Optional CI auto-revert policy (§9) | Parked (184k states) |

### 8.3 Post-Proof Assurance Layers (Implementation Phase)
1. **Rust core, deterministic-by-construction:** All clock, RNG, concurrency, I/O, and adapter calls sit behind injectable traits.
2. **Model-based trace replay:** Export traces from Quint and assert state equivalence against the Rust core.
3. **Deterministic Simulation Testing (DST):** Seeded `madsim`/`turmoil` runs injecting crashes, slow adapters, failed writes, and high contention.
4. **Property testing (`proptest`):** Hash invariance under rename/move, projection determinism, import→project→import isomorphism, N-way merge commutativity.
5. **Differential testing per Language Adapter:** Compare scoped `validate_overlay` against full native compiler runs (`tsc`, `go build`, `pyright`, etc.).
6. **Trace validation:** Log production commits and check offline conformance to the Quint spec.

---

## 9. Parked / Optional Layer: Verification & CI Consumers

Everything related to automated test execution, coverage maps, test-skipping tiers, and post-commit `green` promotion is **explicitly outside the SACE core**.

The core provides three clean primitives that any CI system can build on:
1. **Commit events** listing exact changed `symbol_id`s, `body_hash`es, and `contract_hash`es.
2. **Reverse-dependency queries** (`callers` / transitive impact across languages).
3. **Named CAS refs** (so a team's CI can advance `green`, `staging`, or `prod` under whatever policy it prefers).

Teams can keep existing CI untouched via Git export, use SACE graph queries to accelerate their own test runner, or later adopt an optional default verification service (coverage maps, Tier 0/1/2 skipping with full-run Hyrum detection, `green` ref management — see parked reference model `models/parked/green.qnt`).
