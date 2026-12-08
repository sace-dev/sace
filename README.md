# SACE: Symbol-Addressed Code Engine

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="./assets/logo/sace-apollo-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="./assets/logo/sace-apollo-light.svg">
  <img alt="SACE Apollo wordmark" src="./assets/logo/sace-apollo-light.svg" width="360">
</picture>

SACE (pronounced “sayce”) is a self-hosted, symbol-addressed code database where parallel AI agents can work on different functions and types in the same file. Start with fast Rust feedback from warm, incremental checks of edited symbols and their affected callers.



## Install

macOS or Linux

```sh
curl -fsSL https://sace.sh/install | sh
```

Windows (PowerShell)

```powershell
irm https://sace.sh/install.ps1 | iex
```

[Build from source](./docs/SGP_SETUP.md#use-the-sace-cli).

## Quick Start

Run these commands from your project's Git checkout.

**Start SACE** and connect your project to the `sgp` CLI.

```sh
sace up
```

**Share the repo** with another machine. Run the printed `sace join` command there.

```sh
sace share
```

**Review changes** by symbol.

```sh
sace diff
```

**Open a GitHub pull request** when the changes are ready for review.

```sh
sace pr
```

**Check repo status** and sync health.

```sh
sace status
```

The live dashboard is at [localhost:8442](http://127.0.0.1:8442) with `sace up`, or [localhost:8443](http://127.0.0.1:8443) when running the standalone server with its default local HTTP bind.

## Index coverage

Git supplies the tracked and non-ignored untracked files. The import also reads a
repo-level `.saceignore` with Git ignore syntax. Use it to exclude committed generated
code or vendored source. Tracked files are kept through cache and dependency
directory rules. VCS metadata and explicitly ignored paths are excluded.
For a local folder outside Git, setup applies `.gitignore`, `.saceignore`, and the
structural directory rules directly.

Source text is UTF-8 by default. To index a file written in ISO-8859-1, commit
a root `.sace-encodings` file with one exact, case-sensitive path per line.

```text
latin-1 fixtures/tickets-out-agris-fil.golden.FIL
```

SACE decodes the file for analysis and writes its source using the declared
encoding. Lines beginning with `#` are comments. Files containing NUL bytes
remain opaque even with an encoding declaration.

Setup prints the import counts, tracked files missing from the graph, and suggested
rules for tracked generated output. `sace status` shows the initial import manifest.
Pass `sace init --add-suggested-ignores` to append the suggested rules before first
import, or review the rules when setup prompts in an interactive terminal.

- `sace ignore explain path/to/file` shows the rule or marker that applies.
- `sace ignore sync` previews dropped and restored files and warns about live callers.
- `sace ignore sync --apply` saves the boundary change as a SACE commit.
- `sace ignore sync --prune` sweeps reclaimable data. Pruned snapshot contents may be
  unavailable for recovery.
- `sgp dep read 'package::Symbol'` reads declarations from a locally installed dependency.

Use `sace files list --ref <revision>` to inspect the recorded source paths and their
indexing status. `sace files read <path> --ref <revision>` writes the original bytes to
stdout. Add `--follow` to resolve an internal symlink within that revision.
`sace files refresh` imports changes in a registered plain folder and publishes its
source inventory and symbol graph in one SACE commit.
An ordinary symbol commit against a captured native revision also publishes its
file changes in that revision. It preserves untouched bytes, including line
endings and the declared encoding, while earlier revisions remain readable.

Existing `sace.toml` adapter scopes and explicit repo exclusions still apply.

## Why No Feature Branches?

Git forces parallel agents into isolated worktrees and long-lived feature branches because Git merges files by text lines. SACE merges at **symbol granularity** with MVCC (`auto_rebase`), so 10–20+ agents can safely work directly on SACE `main` in parallel — even editing different functions in the same file.

- **Work directly on `main`:** pull only the symbols you need, run affected checks only, and commit small compiling slices (~3–10 symbols) straight to `main`. By default, `[policy.branches]` blocks routine `Role::Commit` branch creation (`policy.main_first`) so agents stay on `main`.
- **Cut clean PRs with `slice_pr` / `sgp pr`:** filter out unfinished work and materialize clean, compiling (optionally stacked) Git PRs off `main` — or export locally without server Git credentials via `sgp pr --export-dir`.
- **Only branch in 4 rare cases (`BranchReason`):** `experiment` (throwaway experiments / A/B bake-offs), `breaking_migration` (multi-step breaking migrations that should not churn live agents mid-flight), `release` (shipped release maintenance such as `release/v0.1`), or `quarantine` (quarantined / untrusted runs).

See the [Main-First Workflow Guide](./docs/MAIN_FIRST_WORKFLOW.md) for `[policy.branches]`, cross-platform `sgp hook-guard` setup (Windows, Linux, macOS), and `sgp pr --export-dir`.

## Documentation

- [Main-first workflow, branch policy, hook-guard, and local PR export](./docs/MAIN_FIRST_WORKFLOW.md)
- [Architecture](./docs/ARCHITECTURE.md)
- [Goals, benchmarks, and roadmap](./docs/GOALS_AND_ROADMAP.md) and [test and build speed](./docs/TESTING_AND_SPEED.md)
- [Quint models and Lean 4 proofs](./docs/VERIFICATION.md)
- [Core and experimental adapters](./docs/MAINTENANCE_SURFACE.md#ring-1-maintenance-inventory-language-adapters) and [writing an adapter](./docs/WRITING_AN_ADAPTER.md)
- [Cross-language contracts (`@sace-contract`)](./docs/MAINTENANCE_SURFACE.md#cross-language-contracts) and [repository rules (`.sace/bridges.toml`)](./docs/MAINTENANCE_SURFACE.md#repository-boundary-rules)
- [Server setup, direct SGP, and mTLS](./docs/SGP_SETUP.md) and [GitHub workflow](./docs/GITHUB_WORKFLOW.md)
- [Contributing](./CONTRIBUTING.md)
