# Review Rules for SACE

How changes to **this repository** are reviewed before they are pushed. These rules govern SACE's own development process; they impose nothing on SACE users or their repositories.

Every PR gets the self-review in §1. Non-trivial PRs also pass the Red-Team Gate in §2.

## 1. Self-Review (every PR)

Read the full `git diff origin/main...HEAD`, not only the files you remember touching.

- **Security:** every new SGP operation or HTTP route enforces auth/RBAC; path inputs stay inside the repository (no `..`, absolute or symlink escapes); no secrets or personal data in logs, errors or fixtures; untrusted input (repository files, SGP arguments, Git data) cannot panic the server or exhaust memory.
- **Concurrency & rollback:** every lock, lease, transaction, pin and scratch directory is released on every error path, `Drop` included; no blocking work (`std::thread::sleep`, synchronous SQLite, process waits) on Tokio workers, only inside `spawn_blocking`; a failed commit leaves no partial state behind.
- **Cross-platform:** child processes start through `sace_host::command` / `sace_host::program_command`; paths go through `sace_host` helpers (Windows `MAX_PATH`, `PATHEXT`, plain paths); parsing tolerates CRLF; shell scripts run on macOS bash 3.2.
- **CLI/SGP integration:** register each new operation, reject unknown arguments, wire the relevant CLI and server entry points, and document the operation.
- **Boundaries:** the hard rules in [`AGENTS.md`](./AGENTS.md) §3 hold, and `cargo xtask check-architecture` passes.
- **Proof fidelity:** a Quint model or Lean proof follows the code's real state machine, and each planted bug violates the invariant it targets.

## 2. Red-Team Gate (non-trivial PRs)

**When (risk-tiered):** required when the diff changes more than 100 lines, or touches `crates/sace-engine`, `crates/sace-model`, `crates/sace-store-*`, `crates/sace-sgp`, auth / concurrency / TLS code in `crates/sace-server`, `models/` or `proofs/`. Skip it for trivial docs, typo and comment-only changes.

**Loop:** builder → mechanical gate (`cargo xtask ci`, plus `bash models/check.sh --changed` when `models/` changed) → a fresh-context, read-only Red-Team Reviewer on `git diff origin/main...HEAD` → builder fixes → Round 2 → `pull_request_create`.

**Proof-of-harm burden.** The reviewer may block only with one of:

1. **A concrete counterexample:** input, interleaving or platform → wrong output, crash, data loss or security hole, shown as a failing test or exact repro steps.
2. **A hard-rule violation:** a binary rule in `AGENTS.md` or this file, cited with `file:line`.
3. **An unfixed sibling or wrapper bypass:** the same bug class still reachable through another callsite, tool, wrapper, adapter or platform path, cited with `file:line`.

Everything else (style, naming, structure preferences, "could be cleaner") is a non-blocking note that the builder may ignore.

**Where to look** (each hit must still meet the burden above):

- Does the fix live in the subsystem that owns the invariant, or does it patch one caller?
- Do sibling callsites, wrappers and adapters share the pattern?
- Did a language-specific assumption leak into the language-agnostic core?
- Do the Quint / Lean artifacts check the real state machine, with a planted bug?
- Windows paths, macOS bash 3.2, CI versus local environment.

**Max 2 rounds, scope locked.** Round 1 reviews the whole diff. Round 2 only checks that each Round 1 blocker was fixed at its root (not band-aided at one callsite) and that the fixes caused no regression; it raises nothing new. Other findings become follow-up issues. After Round 2 the PR proceeds; any unresolved disagreement goes into the PR description for the maintainer.

**Ratchet rule.** Each newly discovered bug class gets a permanent guard in the same PR, or in a linked follow-up before the issue closes: a `cargo xtask check-architecture` rule (`xtask/src/arch.rs`, with a planted-violation unit test), a compile-time type or trait check, or a cross-language regression test. Allowlist entries in `xtask/src/arch.rs` are reviewed debt; the lists only shrink, and a stale entry fails the check.

## 3. Quint Locally

- `bash models/check.sh` with no arguments runs only the models whose `.qnt` changed against `origin/main` (the same as `--changed`); `bash models/check.sh <model>` runs one model. Never sweep all 38 models sequentially for one changed model; `all` is for CI and nightly runs.
- Checks run in parallel (`QUINT_JOBS`) and passes are cached in `models/logs/.cache`; pass `--no-cache` to force a re-run.
- Never add a `sim ... 1 1` check, which only evaluates the initial state (`check-architecture` rule D). Check the property over the real state machine.
