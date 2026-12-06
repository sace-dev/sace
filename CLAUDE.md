# Claude Code Guidance

Follow [`AGENTS.md`](./AGENTS.md), [`REVIEW.md`](./REVIEW.md), and [`CONTRIBUTING.md`](./CONTRIBUTING.md) for all work in this repository.

Key reminders:
- **Use `sgp` on SACE `main`:** Read, search, edit, test, and commit through `sgp`. Keep parallel agents in the existing project workspace. Export to Git when opening a PR.
- **Run parallel agents on SACE `main`:** SACE merges at symbol granularity (`rebase_tx`), so 10–20+ parallel subagents can safely edit different modules — or different functions in the same file — on `main` simultaneously.
- Claim issues by commenting on GitHub before starting work.
- Core protocol/storage/concurrency changes require Quint (with planted bugs), Lean 4 (zero `sorry`), and DST coverage.
- **Pass the 3-stage Red-Team Gate on non-trivial diffs ([`REVIEW.md`](./REVIEW.md) §2 / [`AGENTS.md`](./AGENTS.md) §2.6):** Stage 1 blind, fresh-context, read-only reviewer (never tell it it may become the fixer; proof-of-harm burden only) → on `BLOCK`, Stage 2 replies to that same hot-context reviewer to fix every blocker exclusively via `sgp` (fanning out parallel SACE sessions across modules as needed, never raw disk edits) → Stage 3 fresh-context, read-only Round 2 verifier (scope-locked to Round 1 blockers, max 2 rounds). Use `sace agent template <reviewer|fixer|verifier>` for prompt templates (external repos can opt in via `sace connect --red-team`).
- Run `cargo xtask ci` (and relevant adapter tests under `adapters/`) before opening or updating a PR.
- Keep `sace-model` and `sace-engine` language-agnostic and `unsafe`-free.
- **Use Apollo brand colors & tokens:** For any UI, dashboard, docs site, or CLI styling, use [`assets/logo/`](./assets/logo/) and [`assets/design-tokens/`](./assets/design-tokens/DESIGN_SYSTEM.md) (`tokens.json` / `tokens.css` / `tokens.ts` / `tokens.toml`) rather than ad-hoc colors.
