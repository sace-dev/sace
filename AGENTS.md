# Agent Rules for SACE

Read [`CONTRIBUTING.md`](./CONTRIBUTING.md), [`REVIEW.md`](./REVIEW.md), and [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) before making non-trivial changes. These rules apply to every AI coding agent working in this repository.

## 1. Before You Start

1. **Claim the issue first:** Check open and closed PRs for `#N`, then post a short comment on the issue (for example, `Working on this.`) before writing code. Do not duplicate an issue with a live claim.
2. **Work directly on SACE `main` via `sgp` — never Git worktrees or routine feature branches:** Read only the symbols you need from `main`, edit, run **affected checks only**, and commit small compiling slices straight back to `main` (never touch files on disk or create `git worktree` / `isolation: "worktree"` checkouts). Use `slice_pr` / `sgp pr` to filter out unfinished work and cut clean, compiling PRs off `main`. Only create a SACE branch off `main` for four rare cases: (a) throwaway experiments / A/B bake-offs, (b) multi-step breaking migrations that shouldn't churn live agents mid-flight, (c) shipped release maintenance (`release/v0.1`), or (d) quarantined/untrusted runs.
3. **Fan out boldly straight on `main` with distinct agent IDs:** SACE merges at **symbol granularity** via MVCC (`auto_rebase`), not file or worktree granularity. Multiple agents (10–20+) can safely work in parallel directly on `main` — even editing different functions in the same file. Give each parallel agent its own distinct token (`--agent <id>`) and `SACE_SGP_SESSION` so sticky transactions stay isolated and `seam_signals` tracks multi-agent edits accurately.
4. **Commit small compiling slices:** Commit one coherent, compiling vertical layer at a time (~3–10 symbols) rather than holding 40+ symbols in one transaction, running only affected tests (`sgp test --impacted-only`, `models/check.sh --changed`, `lake build SACE.<ChangedModule>`).
5. **Post-wave Consolidator pass:** After a parallel wave and before cutting a PR, the coordinator runs `sgp diff <wave-start>..main --seam-signals`. If `needs_consolidation` is `false`, skip cleanup. If it is `true`, spawn **one** focused Consolidator that touches **only** the flagged `symbol_ids` / `container_paths` and their `callers`.
## 2. Prove It (Do Not Ship and Hope)

1. **Core changes require Quint + Lean 4 + DST:** Any change to commit semantics, concurrency, branching, merge, GC, storage durability, or auth must include a Quint model + planted negative bug (`models/`), an unbounded Lean 4 proof with zero `sorry`/`admit`/custom axioms (`proofs/SACE/`), and a deterministic simulation test (`crates/sace-sim/tests/it/`).
2. **Every bug fix needs a failing-before regression test.** Crash/parser fixes must add the trigger input to hostile-input or fuzz tests.
3. **Never weaken, delete, or `#[ignore]` tests** to make CI pass.
4. **Report honestly:** Run `cargo xtask ci` plus the suites for every adapter you touch. State exactly what ran and what did not; never report an unrun check as passed.
5. **Run a self-review pass before pushing:** Review the full diff against [`REVIEW.md`](./REVIEW.md) (security, concurrency/rollback, cross-platform, CLI/SGP integration, and boundaries) before pushing or marking a PR ready.
6. **Pass the 3-Stage Red-Team Gate on non-trivial diffs:** For diffs over 100 lines, or touching `sace-engine`, `sace-model`, `sace-store-*`, `sace-sgp`, `sace-server` auth/concurrency/TLS, `models/`, or `proofs/`, run the 3-stage pipeline before `pull_request_create` ([`REVIEW.md`](./REVIEW.md) §2). Skip it for trivial docs and typo fixes.
   - **Stage 1 — Blind, fresh-context, read-only Red-Team Reviewer:** review `git diff origin/main...HEAD` (or `sgp diff <base>..<head>`). **Never tell the reviewer it may become the fixer if it blocks** (prevents soft-finding bias or premature self-patching). Strict **proof-of-harm burden**: block only on a concrete counterexample, a hard-rule violation in `AGENTS.md` or `REVIEW.md`, or an unfixed sibling/wrapper bypass (style and naming never block). Return `APPROVE` or `BLOCK` with `file:line` citations and counterexamples.
   - **Stage 2 — Promote-to-Fixer via SACE (only on `BLOCK`):** reply directly to **that same Round 1 reviewer** (which holds every file, invariant, and counterexample hot in context) instructing it to fix every blocker at its root **exclusively via SACE (`sgp`)** — fanning out parallel SACE sub-sessions/subagents when fixes span multiple modules, never making raw disk edits outside SACE.
   - **Stage 3 — Fresh-context, read-only Round 2 Verifier:** launch a **brand-new** read-only reviewer (distinct session, zero shared author bias), scope-locked strictly to verifying that every Round 1 blocker was fixed at its root without regressions (**max 2 rounds total**).
   - **Built-in CLI templates & external opt-in:** generate stage prompts with `sace agent template reviewer`, `sace agent template fixer`, and `sace agent template verifier`; external teams adopting SACE can opt in with `sace connect --red-team`.
7. **Ratchet every bug class:** Each newly discovered bug class becomes a permanent `cargo xtask check-architecture` rule (`xtask/src/arch.rs`), compile-time type check, or cross-language regression test.
8. **Run Quint locally by change:** `bash models/check.sh --changed` (the default with no arguments) or `bash models/check.sh <model>`. Never sweep all 38 models sequentially for one changed model; checks run in parallel (`QUINT_JOBS`) with a pass cache (`--no-cache` to bypass).

## 3. Hard Codebase Boundaries

`cargo xtask check-architecture` (part of `cargo xtask ci`) enforces the mechanical parts of these rules.


- `unsafe_code = "forbid"`, pedantic Clippy `-D warnings`, no `unwrap`/`expect`/`panic`/`todo`/`unimplemented`/`wildcard_imports` in production code.
- Keep `sace-model` and `sace-engine` 100% language-agnostic. Put language logic behind `LanguageAdapter` ([`docs/WRITING_AN_ADAPTER.md`](./docs/WRITING_AN_ADAPTER.md)) and register any new adapter, framework bridge, or test runner in [`docs/MAINTENANCE_SURFACE.md`](./docs/MAINTENANCE_SURFACE.md).
- Keep `rusqlite` and `zstd` strictly inside `crates/sace-store-sqlite` (`deny.toml`).
- **Minimal dependencies:** Strongly prefer stdlib and existing workspace crates over adding new third-party dependencies. Never add a crate without justifying why stdlib is insufficient; any approved dependency must be permissive (MIT, Apache-2.0, BSD, ISC, Zlib, Public Domain). Never read or copy GPL/LGPL/AGPL code.
- **Brand & UI tokens (Apollo):** All SACE web apps, dashboards, docs, and CLI/TUI UIs MUST use the canonical Apollo brand assets ([`assets/logo/`](./assets/logo/)) and design tokens ([`assets/design-tokens/`](./assets/design-tokens/DESIGN_SYSTEM.md): `#171B20` slate, `#F4EBD9` cream, `#F8F7F4` off-white, `#D86036` terracotta, `#DCA54A`/`#C99536` ochre, `#477F91` teal). Do not invent ad-hoc hex colors; consume `tokens.css`, `tokens.ts`, `tokens.toml`, or `tokens.json` directly and run `python3 assets/design-tokens/build_tokens.py --check` if editing tokens.
- Never commit secrets, personal details, `.claude/`, `.cursor/`, or scratch files, never pass `--no-verify`, and do not edit `.github/workflows/` inside feature PRs.
