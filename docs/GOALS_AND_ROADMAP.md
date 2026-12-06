# Goals, Benchmarks, and Roadmap

## Core Goals

1. **Language-agnostic symbol DAG.** Store code from any language inside one uniform content-addressed MVCC graph ([`crates/sace-model/src/lib.rs`](../crates/sace-model/src/lib.rs)). Keep all language parsing, resolution, typechecking, and formatting behind the `LanguageAdapter` protocol (see [`docs/MAINTENANCE_SURFACE.md`](./MAINTENANCE_SURFACE.md)).
2. **Safe concurrency for agent swarms.** Let many AI agents edit different symbols in the same file concurrently without file-level serialization. Catch signature skew, scope collisions, multi-dependency conflicts, and container ordering skew before a commit lands ([`crates/sace-engine/src/commit.rs`](../crates/sace-engine/src/commit.rs)).
3. **Arbitrary N-way causal merges.** Merge 2, 3, or N branches with causal dominance and orthogonal body/metadata merging, independent of merge order ([`crates/sace-engine/src/merge.rs`](../crates/sace-engine/src/merge.rs)).
4. **Bounded RAM and O(k) storage.** Keep server memory bounded regardless of repository size or commit depth. Persist only the `k` changed symbols per commit in SQLite WAL storage and reclaim unreachable snapshots and blobs through exact GC ([`crates/sace-store-sqlite/src/lib.rs`](../crates/sace-store-sqlite/src/lib.rs)).
5. **Fast formal verification.** Verify protocol safety with exhaustive Quint models ([`models/`](../models/)) paired with planted negative bugs and unbounded Lean 4 proofs ([`proofs/SACE.lean`](../proofs/SACE.lean)) with zero `sorry` or custom axioms.
6. **Zero lock-in Git compatibility.** Project snapshots cleanly to standard files, surgical exports, and Git branches/PRs so human reviewers stay in normal pull requests ([`crates/sace-git/src/lib.rs`](../crates/sace-git/src/lib.rs)).

## Non-Goals

- **Two-way file synchronization.** Flat files are projected output. Continuous two-way syncing reintroduces heuristic identity matching on every edit.
- **Language-specific logic in the Rust core.** `sace-model` and `sace-engine` stay 100% language-agnostic; language and framework knowledge belongs in Ring 1 adapters and Ring 2 bridges/runners ([`docs/MAINTENANCE_SURFACE.md`](./MAINTENANCE_SURFACE.md)).
- **CI policy hardcoded inside the core engine.** Asynchronous `green` ref promotion, bisect policy, and auto-revert workflows belong in an external consumer layer (design parked in [`models/parked/green.qnt`](../models/parked/green.qnt)).

## Formal Verification Status

On current `main`, SACE maintains **35 Quint models** under [`models/`](../models/) and **35 Lean 4 proof modules** imported in [`proofs/SACE.lean`](../proofs/SACE.lean), built with zero `sorry`, zero `admit`, and no custom axioms, backed by deterministic simulation and E2E suites in the workspace. See [`docs/VERIFICATION.md`](./VERIFICATION.md) for the full verification gate and module breakdown, and [`docs/TESTING_AND_SPEED.md`](./TESTING_AND_SPEED.md) for the tiered local and CI test workflow.

## Benchmarks

SACE's benchmarking and load-testing harnesses live directly in the repository:

- **Tiered test, build, and adversarial verification workflow:** [`docs/TESTING_AND_SPEED.md`](./TESTING_AND_SPEED.md)
- **Real-project 12-pillar benchmark suite:** [`scripts/run_12_pillar_bench.py`](../scripts/run_12_pillar_bench.py)
- **Multi-agent SGP swarm benchmark:** [`scripts/swarm_bench.py`](../scripts/swarm_bench.py)
- **Synthetic HTTP SGP load and chaos harness (`sace-hammer`):** [`crates/sace-server/src/hammer.rs`](../crates/sace-server/src/hammer.rs)

Fresh `v0.1.0` benchmark numbers measured on current `main` will be published alongside the release (tracked in [#24](https://github.com/sace-dev/sace/issues/24) and [#67](https://github.com/sace-dev/sace/issues/67)).

## Roadmap

Milestones track the open GitHub roadmap in `sace-dev/sace`:

### v0.1.0

- Ship the self-hosted daily loop (`sace up`, `sace share` / `join`, `sace diff`, `sace pr`, `sace status`) with built-in Oxc TypeScript/SFC and Ruff Python defaults, core Rust/Quint/Lean/Markdown/HTML/CSS/Config/Text adapters, and the live status UI.
- Publish cross-platform prebuilt binaries and verified installers ([#105](https://github.com/sace-dev/sace/issues/105)) along with fresh `v0.1.0` release benchmarks.

### v0.5

- **Portability & Windows CI:** run Rust and adapter suites on Windows ([#134](https://github.com/sace-dev/sace/issues/134)) and unify host-path operations behind one clippy-enforced module ([#135](https://github.com/sace-dev/sace/issues/135)).
- **Validation & adapter hardening:** enforce the snapshot-only validation invariant with a divergent-disk harness ([#137](https://github.com/sace-dev/sace/issues/137)), expand real-world layout import/edit/export round-trips ([#136](https://github.com/sace-dev/sace/issues/136)), replace ecosystem special cases with unified runner/package-manager/sandbox ports ([#222](https://github.com/sace-dev/sace/issues/222)), and harden `sace-server proxy` ([#138](https://github.com/sace-dev/sace/issues/138)).
- **Formal & core hardening:** harden N-way merge DAG semantics ([#26](https://github.com/sace-dev/sace/issues/26)) and extend Quint + Lean 4 GC proofs for `delete_ref` / `delete_branch` ([#27](https://github.com/sace-dev/sace/issues/27)).
- **Fast Rust Stage 2 & benchmarks:** in-memory `rustc_driver` validation daemon ([#6](https://github.com/sace-dev/sace/issues/6)), content-addressed proc-macro expansion cache ([#33](https://github.com/sace-dev/sace/issues/33)), published 12-pillar benchmarks ([#24](https://github.com/sace-dev/sace/issues/24)), and repeatable 50-agent `sace-hammer` soak thresholds ([#67](https://github.com/sace-dev/sace/issues/67)).

### v1.0.0

- **Fast Rust Stage 3:** crate-free per-function Rust compilation with SQLite trait/macro cache and Cranelift codegen ([#7](https://github.com/sace-dev/sace/issues/7)).
- **1.0 stability contract:** versioned SQLite schema migrations plus frozen `LanguageAdapter`, SGP, and REST v1 contracts ([#108](https://github.com/sace-dev/sace/issues/108)).
- **Release & security hardening:** macOS/Windows code signing, SLSA provenance and SBOMs, package-manager distributions, and an external security audit ([#109](https://github.com/sace-dev/sace/issues/109)).

### Post-1.0 / Parked Backlog

- **Broader language ecosystem:** opt-in experimental adapters (PHP, Go, Swift, standalone SFC, SQL, HCL — see [`docs/MAINTENANCE_SURFACE.md`](./MAINTENANCE_SURFACE.md#experimental--parked)) and planned built-in/Tier-2 adapters (GraphQL [#14](https://github.com/sace-dev/sace/issues/14), Protocol Buffers [#15](https://github.com/sace-dev/sace/issues/15), Prisma [#16](https://github.com/sace-dev/sace/issues/16), TLA+, Kotlin, C/C++, C#, Java, Ruby, Dart).
- **Review, policy & UI:** embedded Web UI review/observatory views ([#106](https://github.com/sace-dev/sace/issues/106)), server-computed risk tiers and `ReviewPacket` promotion ([#103](https://github.com/sace-dev/sace/issues/103), [#25](https://github.com/sace-dev/sace/issues/25)), and expanded architectural boundary rules ([#29](https://github.com/sace-dev/sace/issues/29)).
- **Fleet scale & distribution:** 2,000+ concurrent agent server scaling and bisecting group commit ([#98](https://github.com/sace-dev/sace/issues/98), [#102](https://github.com/sace-dev/sace/issues/102)), distributed server delta sync ([#35](https://github.com/sace-dev/sace/issues/35)), and WAL footprint reduction ([#28](https://github.com/sace-dev/sace/issues/28)).
- **R&D:** virtual `sace://` IDE extension ([#5](https://github.com/sace-dev/sace/issues/5)), Verus verification of production kernels ([#31](https://github.com/sace-dev/sace/issues/31)), async `green` ref ([#41](https://github.com/sace-dev/sace/issues/41)), node-level read authority ([#44](https://github.com/sace-dev/sace/issues/44)), composable feature transactions ([#45](https://github.com/sace-dev/sace/issues/45)), graph-native release targets ([#46](https://github.com/sace-dev/sace/issues/46)), and live binary hot-patching ([#32](https://github.com/sace-dev/sace/issues/32)).
