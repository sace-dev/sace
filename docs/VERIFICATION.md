# Formal Verification and Testing

SACE follows a strict verification gate: model every protocol boundary in Quint, prove unbounded correctness in Lean 4, then test the Rust implementation with deterministic simulation, property tests, fuzzing, and live compiler runs.

## 1. Quint Exhaustive Models (`models/`)

Run the full suite with `./models/check.sh all` (**375/375 checks passing across 19 models**). Every protocol guard has a paired planted-bug mutation that must violate its target invariant while leaving unrelated invariants intact.

| # | Model | File | Checks | Core Exhaustive States / Time | Planted Bugs Caught |
|---|---|---|---|---|---|
| 1 | Core Commit Protocol (incl. tx survival + explicit abort) | `models/commit.qnt` | 22/22 | `realSound` 484k (15s), `realDynamic` 621k (15s), 4-agent sim 10k traces | 13/13 |
| 2 | N-Way Causal Merge | `models/merge.qnt` | 8/8 | `real3` 6.5k (4s), 6-way sim 10k traces | 3/3 |
| 3 | Snapshot Pinning, Named Refs, Guarded `delete_ref` & GC | `models/gc.qnt` | 8/8 | `real` 234,160 (4s) | 4/4 |
| 4 | Piggybacked Warnings | `models/warnings.qnt` | 4/4 | `real` 762k (32s) | 3/3 |
| 5 | Memory & Bounded RAM | `models/memory.qnt` | 6/6 | `real` 12.6k (4s) | 4/4 |
| 6 | Careful Synchronization | `models/sync.qnt` | 7/7 | `sync_real` 104.7k (4s) | 5/5 |
| 7 | O(k) Delta & HEAD Indexes (+ deletable branch ref) | `models/delta.qnt` | 8/8 | `delta_real` 683,720 (5s) | 5/5 |
| 8 | PR-Ready Git Bridge (slices + surgical export) | `models/slice.qnt` | 5/5 | `slice_real` 6.5k (4s) | 3/3 |
| 9 | Staged Write Re-Extraction | `models/extract.qnt` | 7/7 | `extract_real` 4,256 (7s) | 2/2 |
| 10 | Workspace Crate DAG & Purity Boundary | `models/workspace_dag.qnt` | 10/10 | `dag_real` 603 (8s) | 4/4 |
| 11 | 3-Tier Rust Validator (`ra` + direct `rustc` + `cargo`) | `models/rust_validator.qnt` | 18/18 | `rust_real` 312,954 (5s) | 6/6 |
| 12 | Full Authoring Lifecycle & Sandboxed `run_tests` | `models/authoring.qnt` | 25/25 | `authoring_real` 556k (5s), `authoring_real_move` 625k (5s) | 6/6 |
| 13 | Polyglot Router, Cross-Language Contracts & Body FTS5 | `models/polyglot.qnt` | 23/23 | `polyglot_real` 44,626 (5s) | 7/7 |
| 14 | Barrels, Atomic Rename, Sparse Sandbox & BM25 Search | `models/scale_and_discovery.qnt` | 20/20 | `scale_real` 505,790 (10s) | 6/6 |
| 15 | Rust Adapter Scale & Safety (globs, workspaces, `+x`, `cfg(test)`, watchdog) | `models/rust_scale_and_safety.qnt` | 44/44 | `rscale_real` 4,065 (6s) | 12/12 |
| 16 | Fidelity & Fast Slice (minimal slice, lossless projection, test edges/cache, baseline-delta `TS2307`, empty-tx guard) | `models/fidelity_and_fast_slice.qnt` | 55/55 | `fs_real` 16,013 (10s) | 14/14 |
| 17 | Networked Tx Server (leases + reaper, idempotency, parallel Phase 1 + Phase 2 CAS, failed-commit survival, staged reads) | `models/network_tx_server.qnt` | 43/43 | `ntx_real` 189,722 (17s) | 12/12 |
| 18 | O(k) VM Delta Bundles & SQLite WAL ReadPool (equivalence, hard-link/path safety, tx-owner ACL, pinned reads, lock order) | `models/delta_and_readpool.qnt` | 41/41 | `dr_real` 210,618 (12s) | 9/9 |
| 19 | Atomic Live Adapter Promotion (byte-exact gate, fail-closed `422`, journaled crash recovery, MVCC tx safety, Admin + `*`-for-stdio RBAC) | `models/adapter_promotion.qnt` | 28/28 | `pr_real` 56,966 (17s) | 8/8 |

**Quint ↔ Rust conformance.** Run `cargo test -p sace-sim --test it quint_conformance` to
replay the checked-in ITF fixtures offline. To regenerate them, install the pinned Quint
toolchain with `npm ci --prefix models`, then run `bash models/check.sh traces` from the
repository root. The fixed schedules exercise the commit, rebase, and merge engines and
check the expected outcome and observable state at each step. Like the Rust engine, the
Quint model and `proofs/SACE/Commit.lean` keep a rejected transaction open (`NeedsCheck`,
staged writes and base pin intact) until an explicit `abort`, so the replay compares every
step directly with no glue (planted bug `bugDropTxOnReject` violates `rejectedTxSurvives`).
`commitConformance` uses `MAX_RETRIES = 0` so one model `commit` is exactly one Rust commit
attempt (Rust runs Phase 1, Phase 2 and its stale-retry loop internally). Rust commit IDs are
mapped to the model's integer sequence in execution order. The suite also round-trips
observed Rust execution state through the ITF exporter.

**Unscripted conformance.** `bash models/check.sh itf` (also part of `check.sh all`) generates
fresh random `commitConformance` schedules with `quint run --step fuzzNext` (any interleaving
of begin/stage, check, commit, `rebase_tx` and abort by two agents; `ITF_SEEDS` seeds x
`ITF_STEPS` steps, default 24 x 30, new seeds every run) and replays them step-for-step
against the real `CommitEngine` via `SACE_QUINT_ITF_DIR` (`replay_fresh_quint_traces`, a no-op
without the variable). It found that a commit reverting `HEAD` to earlier content was
deduplicated onto the old content-addressed snapshot, resurrecting stale `sym_ver` /
`last_commit` stamps (an ABA write-conflict hole); the regression is
`content_revert_gets_fresh_versions_and_still_conflicts`.

## 2. Lean 4 Unbounded Proofs (`proofs/`)

Build all proofs with `cd proofs && lake build` (~5 seconds, **42 build jobs across 20 `.lean` files, zero `sorry`, zero custom axioms**, Lean 4.36.0 core with no Mathlib and only standard axioms `propext`, `Quot.sound`, and `Classical.choice` where finite-subset cardinalities require it). `cargo xtask check-sorry` enforces zero `sorry`, `admit`, or `axiom` tokens in CI.

| Module | Unbounded Theorems Proved |
|---|---|
| `SACE/Adapter.lean` | `rename_preserves_body`, `move_preserves_body`, abstract `LanguageAdapter` locality and impact axioms |
| `SACE/Commit.lean` | `commit_preserves_fullValid`, `commit_preserves_coreValid`, `commit_no_lost_updates`, `commit_no_spurious_rejection` |
| `SACE/Merge.lean` | `mergeN_set_invariant`, `mergeOneSym_ancestor_idempotent`, `mergeOneSym_dominance_unique`, `mergeN_sound`, `mergeN_no_silent_body_overwrite` |
| `SACE/GC.lean` | `gc_noDanglingRef`, `gc_noDanglingTxBase`, `gc_openTxTargetRefExists`, `gc_mainExists`, `deleteRef_preserves_inv`, `deletedHead_reclaimable`, `deletedHead_kept_if_live` + counter-witnesses (`unguardedDelete_breaks_openTxTargetRefExists`, `delete_main_breaks_mainExists`) |
| `SACE/Memory.lean` | `ram_strictly_bounded`, `incremental_storage_bound`, `cache_eviction_preserves_durability`, `no_pin_leak_and_exact_gc` |
| `SACE/Sync.lean` | `warm_overlay_exact_coherence`, `slice_validation_equiv`, `acquire_preserves_mutex`, `locked_overlay_no_torn_read`, `compiler_fail_closed`, `pinned_export_atomic_snapshot` |
| `SACE/Delta.lean` | `delta_chain_equiv_full`, `head_index_coherent`, `reverse_edge_index_coherent`, `delta_gc_closure_preserves_chain`, `delta_commit_storage_o_k` |
| `SACE/Slice.lean` | `slice_closure_preserves_valid`, `stacked_slices_reconstruct_target`, `surgical_splice_preserves_untouched`, `clo_minimal`, `splice_noop` |
| `SACE/Extract.lean` | `reextract_refs_catches_new_dep_skew`, `reextract_contract_triggers_caller_recheck`, `reextract_restores_notStale`, `reextract_phase2_commit_sound` + counter-witnesses |
| `SACE/WorkspaceDag.lean` | `workspace_dag_acyclic`, `pure_crates_reach_no_io`, `contract_preserving_check_sound`, `impact_tests_sound`, `reverse_closure_sound` |
| `SACE/RustValidator.lean` | `version_monotone_rejects_stale`, `vfs_sync_matches_target`, `direct_rustc_flag_coherent`, `hybrid_commit_sound`, `ra_only_unsound_on_borrowck`, `fail_closed_fault_preserves_soundness`, `bounded_resources_inductive` |
| `SACE/Authoring.lean` | `concurrent_creates_same_container_preserve_both`, `phase2_authoring_preserves_well_formed`, `import_staleness_guard_preserves_soundness`, `test_sandbox_overlay_equiv`, `test_sandbox_pin_gc_safe_and_cleanup` + counter-witnesses |
| `SACE/Polyglot.lean` | `router_fail_closed_unknown_lang`, `router_preserves_cross_lang_soundness`, `atomic_polyglot_upgrade_preserves_sound`, `body_fts_delta_preserves_coherence`, `body_fts_delta_touch_bound` + counter-witnesses |
| `SACE/ScaleAndDiscovery.lean` | `barrel_resolve_terminates_and_sound`, `atomic_rename_preserves_caller_coherence`, `sparse_overlay_preserves_repo_and_matches_full`, `search_fts_delta_preserves_exact_query`, `surgical_grouped_equiv_naive` + counter-witnesses |
| `SACE/RustScaleAndSafety.lean` | `crate_index_grouped_eq_naive`, `glob_resolve_terminates_bounded_exact`, `manifest_route_exact`, `multi_workspace_commit_fail_closed`, `mirror_preserves_exec_bits`, `tracked_target_preserved`, `inline_mod_scope_resolves`, `cfg_test_validation_sound`, `no_orphan_on_parent_death` + counter-witnesses |
| `SACE/FidelityAndFastSlice.lean` | `minimal_slice_validate_eq`, `minimal_slice_necessary`, `project_import_id`, `crate_name_resolution_exact`, `cfg_test_flag_exact`, `deleted_routing_fail_closed_sound`, `cache_trace_coherent`, `baseline_delta_sound`, `no_empty_commits_trace` + counter-witnesses |
| `SACE/NetworkTxServer.lean` | Lease-backed tx expiry & reaper pin reclamation, atomic idempotent retry cache, parallel Phase 1 + Phase 2 CAS (`deps(impacted)` soundness + `counter_witness_cas_without_impacted_deps`), failed-commit tx survival, staged-read overlay equivalence |
| `SACE/DeltaAndReadPool.lean` | `snapshot_delta_sound`, `tx_delta_sound`, `apply_rejected_unchanged`, `exec_preserves_base_image`, `apply_retry_after_partial`, `tx_delta_noninterference`, `pooled_read_single_snapshot`, `readpool_protocol_acyclic`, `readpool_slot_steps_readonly` + counter-witnesses |
| `SACE/AdapterPromotion.lean` | `promotion_byteExactPreserved`, `promotion_failClosed`, `promotion_registryGraphCoherent`, `promotion_coherentAfterCrash`, `promotion_concurrentTxSafe`, `promotion_adminGated`, `promotion_repoAdminNoStdio` (unbounded containers, agents, languages, promotions, crashes) |

## 3. Rust Implementation Verification (`cargo xtask ci`)

All **295/295 workspace tests** (plus **58 `adapters/rs`**, **17 `adapters/ts`**, **9 `adapters/py`**, **122 `adapters/php`** including 24 real `sace-sgp` Laravel E2E checks, and **3 `fuzz`** tests = **504 total**) pass under zero-warning strict pedantic Clippy (`cargo clippy --workspace --all-targets -- -D warnings`):

- **Multi-Repo HTTPS/mTLS Server & 50-Client Swarm (`crates/sace-server`, 116 unit + 14 real-HTTPS E2E):** Pure-Rust `rustls`/`ring` HTTPS + mTLS, scoped SHA-256 Bearer tokens & RBAC/repo ACLs, multi-repo LRU `RepoRegistry` with zero-downtime live reload (`tokens.json` / `registry.json` / `POST /v1/admin/reload`), SQLite WAL `ReadPool` (4 tests incl. deterministic snapshot pinning + 16-reader concurrency), unified durable MCP + REST lease-backed `active_txs` + idempotency + background reaper, parallel two-phase `CompilerPool`, MCP Streamable HTTP (64-session-per-agent cap), JSON REST API, unified `EventHub` SSE fanout across REST/MCP/RepoHandle, `O(k)` VM delta bundles + atomic applicator, Prometheus `/metrics` & per-agent rate limiter, stdio-to-HTTPS `proxy`, and a 50-client real-TLS swarm (60/60 consecutive runs).
- **PHP / Laravel Adapter (`adapters/php/`, 98 unit + 24 `sace-sgp` E2E):** Full `nikic/php-parser` AST adapter with first-class method-level symbols, universal route discovery outside `routes/` (`bootstrap/app.php` `withRouting`/`then:`, providers, `glob`), auto-raised memory limit (`164 MB` peak import on 5,000-file Laravel repo), byte-for-byte verification across real `laravel/framework` (1,500 files / 14,845 symbols, 13,232 methods) and ecosystem packages with 0 false errors, `.blade.php` exclusion, optional baseline-delta PHPStan/Larastan hook, and per-PID isolated scratch dirs.
- **Pure-Rust Markdown & Cursor Rules Adapter (`crates/sace-adapter-md/`, 22 unit + 14 engine E2E + 2 `sace-sgp` binary E2E):** Zero-dependency `.md`/`.mdc` section & YAML frontmatter symbols, fenced-code safety, byte-for-byte round-trip across all repo docs, cross-doc `#anchor` impact validation, doc-to-code `callers` via `MarkdownOverlay`, and 3-mode downward link ratchet (`baseline-delta`, `touched-section`, `strict`).

- **Monorepo Scale, Refactoring Rename, BM25 Search & Agent UX (`scale_and_discovery_e2e.rs`, `adapters/ts/src/__tests__/adapter.test.ts`):** `O(S)` grouped + `O(k)` commit-history surgical export (`132.5 ms` full / `1.6 ms` MCP on 10k files / 50k symbols), sparse overlay `run_tests` on 7,100 files + 612 MiB large blobs (`52 ms`, `< 1 KiB` copied, zero `repo_root` mutation), atomic refactoring `rename_symbol` across TypeScript (AST + barrels + `tsgo --noEmit` + `node --test`) and Rust (`proc_macro2` + `cargo test`) with concurrent-caller race rejection, `O(k)` BM25 `semantic` / `hybrid` RRF search (`0.20 ms` store / `0.59 ms` MCP, VACUUM-stable), TS `tsconfig` `paths` + workspace `package.json` + cyclic barrel resolution + `Unresolved` edge coverage reporting, `.gitignore` default filtering, `confirm_clear` import wipe guard, commit-SHA reads, and per-agent authorship (`--agent-id`, `SACE_AGENT_ID`, `clientInfo.name`, `begin_tx`).

- **Deterministic Simulation Testing (`dst_and_proptest.rs`, `extract_soundness_e2e.rs`, `authoring_and_tests_e2e.rs`, `polyglot_and_fts_e2e.rs`):** 100 seeds static-sound, 50 seeds dynamic-partial, 64 seeds x `{MemoryStore, SqliteStore}` body-re-extraction DST with ablated negative controls, 40 seeds x `{MemoryStore, SqliteStore}` full authoring DST + cross-store lockstep agreement check, and 32 seeds x `{MemoryStore, SqliteStore}` polyglot cross-language contract + FTS5 DST.
- **Polyglot Router, Cross-Language Contracts & Body FTS5 E2E (`polyglot_and_fts_e2e.rs`):** Live Rust + TypeScript + Python full-stack repo in one SQLite DB and one MCP server, verifying cross-language `callers`, breaking backend rename/type rejection at exact consumer lines, concurrent cross-language race detection, atomic 3-language commits, unknown-language fail-closed checks, and `0.08–0.20 ms` contentless FTS5 body grep verified across edits, deletes, GC, legacy backfill, and SQLite `VACUUM`.
- **Full Authoring & Sandboxed `run_tests` E2E (`authoring_and_tests_e2e.rs`):** `create_container`, `create_symbol`, `update_container_imports`, `delete_container`, and sandboxed `run_tests` across TypeScript (`node --test`), Python (`pytest`), and Rust (`cargo test`), plus all concurrent Phase 2 guards, N-way merge container lifecycle, process-group timeout kill, output truncation, and GC pin safety.
- **Property Tests (`proptest`):** Body-hash invariance under rename/move, warning cursor monotonicity without duplicates or silent staleness.
- **Regression, Security & Memory Tests:** Lean 4 multi-dependency interaction skew regression, interactive `rebase_tx`, 5-way orthogonal merge, `SqliteStore` bounded RAM + O(k) blob dedup + delta-GC compaction, and a `decode_blob` regression test rejecting a 20-byte corrupt zstd frame declaring 2^62 bytes without OOM.
- **TypeScript 7 (`tsgo`) E2E (`ts_adapter_e2e.rs`, `storage_and_tsgo_bench.rs`, `swarm_e2e.rs`, `git_bridge_e2e.rs`, `extract_soundness_e2e.rs`):** `tsgo --api` warm daemon vs CLI vs `tsc`, 5-agent concurrent swarm E2E, surgical `export_git`, stacked `slice_pr`, incremental `sync_from_git`, and concurrent new-call vs signature-change races.
- **Python 3 E2E (`py_adapter_e2e.rs`, `extract_soundness_e2e.rs`):** Pure stdlib import/project round-trip, concurrent same-file edits, 3-way merge, live MCP stdio server, and re-extraction soundness.
- **Rust Adapter E2E (`rs_adapter_e2e.rs`):** Import/project round-trip, dogfooding on `crates/sace-engine`, differential parity between `cargo`, direct `rustc`, warm `rust-analyzer`, and `hybrid` (including borrowck `E0382`, manifest invalidation, RA crash fallback, and warm latency/RSS benchmarks).
- **Live MCP Stdio Binary E2E (`crates/sace-sgp/tests/mcp_stdio_e2e.rs`):** Spawns the real `sace-sgp` executable with `tsgo` and SQLite WAL, runs `initialize`, `ping`, `tools/list`, edit/commit/export/GC, restarts against the same DB, and confirms durability.
- **Additional Tooling (`docs/TESTING_AND_SPEED.md`):** `cargo-nextest` profiles (`.config/nextest.toml`), `cargo-mutants` (`mutants.toml`), `cargo-deny` (`deny.toml`), and standalone `cargo-fuzz` targets (`fuzz/`).
