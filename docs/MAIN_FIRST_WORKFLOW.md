# Main-First Workflow, Branch Policy & Local PR Export

SACE is built to run **directly on `main`** by default — without Git worktrees or routine feature branches. This guide covers why `main`-first works, the four sanctioned branch exceptions, server- and engine-enforced `[policy.branches]` rules, cross-platform `sgp hook-guard` setup on Windows, Linux, and macOS, and credential-free local PR export via `sgp pr --export-dir`.

## Why SACE Is `main`-First

Git merges files by text lines, which forces parallel AI agents into isolated Git worktrees and long-lived feature branches that drift and collide at merge time. SACE stores code as a **symbol-addressed dependency graph** with optimistic two-phase commit and symbol-level MVCC (`auto_rebase`):

- **Parallel work directly on `main`:** 10–20+ agents can read, edit, validate, and commit different modules — or even different functions and types in the same file — concurrently on SACE `main`.
- **Isolated sticky transactions:** Give each parallel agent its own `SACE_AGENT` and `SACE_SGP_SESSION` (or `--session` / `--token-file`). Each agent opens an isolated sticky transaction on `main`, runs affected checks only (`sgp test --impacted-only`), rebases cleanly when `main` advances (`sgp tx rebase`), and commits small compiling slices (~3–10 symbols).
- **Post-wave seam check:** After a parallel wave, run `sgp diff <wave-start>..main --seam-signals`. If `needs_consolidation` is `true`, run one focused consolidator over only the flagged symbols and their callers before cutting a PR.
- **Clean PRs sliced off `main`:** Instead of isolating work upfront in branches, filter out unfinished work at publish time with `sgp pr` / `slice_pr` to materialize compiling single or stacked PRs off `main`.

## The 4 Sanctioned Branch Exceptions (`BranchReason`)

Branches remain available for four explicit operational cases modeled by the typed `BranchReason` enum:

| `BranchReason` | When to use |
| --- | --- |
| `experiment` | Throwaway experiments or A/B bake-offs that should not land on `main` |
| `breaking_migration` | Multi-step breaking migrations that would churn live parallel agents mid-flight |
| `release` | Shipped release maintenance branches (for example `release/v0.1`) |
| `quarantine` | Quarantined or untrusted agent runs isolated from `main` |

Routine feature work, bug fixes, refactors, and parallel subagent tasks belong on `main`, not on a branch.

## Server- & Engine-Enforced Policy (`[policy.branches]`)

SACE enforces the `main`-first invariant in the engine and server via `[policy.branches]` in `sace.toml` (see [REPO_CONFIG.md](./REPO_CONFIG.md#branch-policy)):

```toml
[policy.branches]
allow_agent_create = false        # default: Role::Commit tokens are denied branch creation
require_reason_for_admin = false  # default: Role::Admin can create branches with optional reason
allowed_reasons = ["experiment", "breaking_migration", "release", "quarantine"]
```

### Enforcement Behavior

- **Default (`allow_agent_create = false`):** Any `Role::Commit` token calling `create_branch` — via SGP (`{"op":"branch","action":"create",...}`), JSON-RPC `create_branch`, or REST `POST /v1/repos/{repo}/branches` — is denied with `POLICY_DENIED` (`rule_id: "policy.main_first"`, HTTP `403`) and an actionable fix hint directing the caller to `main` + `sgp pr` / `slice_pr`.
- **Opt-in agent branching (`allow_agent_create = true`):** `Role::Commit` tokens can create a branch **only** by passing a typed `reason` present in `allowed_reasons`. Omitting `reason` or passing an unlisted reason fails closed with `POLICY_DENIED`.
- **Administrator branching (`Role::Admin`):** Admin tokens succeed by default and validate `reason` whenever supplied. Set `require_reason_for_admin = true` to require a typed `reason` from `allowed_reasons` for administrators as well.
- **Audit visibility:** `list_branches` and `sace status` report `reason`, `created_by`, and warnings for active non-`main` branches so stray branches stay visible.

### Formal Verification

The branch creation policy is verified across all three tiers of SACE's proof standard:

- **Bounded Quint model:** `models/branch_policy.qnt` (exhaustive state-space checks with paired planted-bug mutations verifying fail-closed enforcement across roles, reasons, and configuration).
- **Unbounded Lean 4 proof:** `proofs/SACE/BranchPolicy.lean` (zero `sorry`, `admit`, or custom axioms).
- **Deterministic simulation tests (DST):** `crates/sace-sim/tests/it/branch_policy_dst.rs`.

## Cross-Platform `sgp hook-guard` (Windows, Linux, macOS)

`sgp hook-guard` is a local-only `PreToolUse` hook (~1 ms, no network or daemon calls) that steers agents to `sgp` on `main` inside SACE-managed repositories.

### Guard Decision Matrix

| Command / tool call | Default decision |
| --- | --- |
| `git worktree` (any subcommand) | **Deny** — steers to working directly on SACE `main` + `sgp pr` |
| Routine `sgp branch create` or `sgp run` payloads with `branch` / `create` | **Deny** — unless `[policy.branches] allow_agent_create = true` in `sace.toml` with a valid `--reason`, or `SACE_ALLOW_BRANCH=1` |
| Mutating `sgp --ref <non-main>` commands (`edit`, `write-file`, `rename`, `move`, `commit`, etc.) | **Deny** — unless allowed by `[policy.branches]` or `SACE_ALLOW_BRANCH=1` |
| Read-only inspection against tracking/base refs (`sgp --ref origin-main read ...`, `sgp diff`) | **Allow** |
| Raw disk writes (`Edit`, `Write`, `sed -i`, `tee`, `>`) on tracked paths | **Deny** — steers to `sgp edit` / `sgp write-file` |
| Escape hatches: `SACE_ALLOW_BRANCH=1` (branch checks only) or `SACE_BYPASS_GUARD=1` (all checks) | **Allow** |

### Shell & Path Normalization Across OSes

`sgp hook-guard` parses commands and paths consistently across every supported host:

- **Linux:** `sh`, `bash`, `zsh`
- **macOS:** `zsh`, `bash`
- **Windows:** PowerShell (`pwsh.exe`, `powershell.exe`), Command Prompt (`cmd.exe /c`), and Git Bash — handling `.exe` / `.cmd` / `.bat` / `.ps1` command-name normalization, PowerShell `Set-Location` / `sl`, the PowerShell `&` call operator, Windows drive letters (`C:\...`), and backslash paths.

### Configuration Examples

Add the hook to `.claude/settings.json` (project) or your user settings file. Pass `--exit-code` for harnesses expecting exit status `2` with the denial reason on stderr instead of Claude Code JSON, and `--mutations-only` (or `SACE_GUARD_READS=0`) if local read tools should remain allowed.

#### Linux (`~/.claude/settings.json` or `.claude/settings.json`)

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Edit|Write|MultiEdit|NotebookEdit|Read|Grep|Glob|Bash",
        "hooks": [{ "type": "command", "command": "sgp hook-guard" }]
      }
    ]
  }
}
```

Ensure `~/.sace/bin` (or `~/.local/bin`) is on `PATH` for non-interactive shells, or specify the full path `"/home/<user>/.sace/bin/sgp hook-guard"`.

#### macOS (`~/.claude/settings.json` or `.claude/settings.json`)

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Edit|Write|MultiEdit|NotebookEdit|Read|Grep|Glob|Bash",
        "hooks": [{ "type": "command", "command": "/Users/<user>/.sace/bin/sgp hook-guard" }]
      }
    ]
  }
}
```

#### Windows (PowerShell / `cmd.exe`, `%USERPROFILE%\.claude\settings.json`)

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Edit|Write|MultiEdit|NotebookEdit|Read|Grep|Glob|Bash",
        "hooks": [
          {
            "type": "command",
            "command": "C:\\Users\\<user>\\.sace\\bin\\sgp.exe hook-guard"
          }
        ]
      }
    ]
  }
}
```

Setting escape hatches in Windows shells for a sanctioned branch or maintenance session:

```powershell
# PowerShell: allow sanctioned branch commands only
$env:SACE_ALLOW_BRANCH = "1"
# PowerShell: bypass all hook-guard checks for this shell
$env:SACE_BYPASS_GUARD = "1"
```

```cmd
:: Command Prompt (cmd.exe)
set SACE_ALLOW_BRANCH=1
set SACE_BYPASS_GUARD=1
```

## Credential-Free Local Sliced PR Export (`sgp pr --export-dir`)

When the SACE server holds no Git push credentials — offline, air-gapped, locked-down CI/enterprise, or multi-OS setups — use `sgp pr --export-dir <dir>` to materialize clean, compiling single or stacked PR slices directly to a local directory.

### Common Invocations

```bash
# Single sliced PR off main (export directory outside the repo checkout)
sgp pr --export-dir /tmp/pr-feature --title "feat: enforce main-first policy"

# Stacked compiling PR slices (writes /tmp/pr-stack/slice-01/, slice-02/, ...)
sgp pr --stack --export-dir /tmp/pr-stack

# Explicit commit subset (dependency-closed into a compiling slice)
sgp pr --commits c1a2b3,d4e5f6 --export-dir /tmp/pr-slice

# Filter commits authored by one parallel worker
sgp pr --agent worker-1 --export-dir /tmp/pr-worker-1

# Plan and inspect the slice without writing files to disk
sgp pr --export-dir /tmp/pr-preview --dry-run
```

On Windows PowerShell, the same flags work with native paths outside the checkout (for example `sgp.exe pr --export-dir C:\temp\pr-feature --title "feat: ..."`).

### Export Layout & `sace-pr.json` Manifest

- **Single slice:** Writes the projected files for the dependency-closed slice into `<dir>/` along with `<dir>/sace-pr.json`, recording `kind`, `schema_version`, `target_ref`, `base_commit_id`, `target_commit_id`, optional `base_git_sha`, `title`, `draft`, `stacked`, and the ordered `slices` array (`index`, `name`, `dir`, `snapshot_id`, `symbols`, `symbol_names`, `paths`, `files_written`, `files_deleted`) for downstream tooling or manual Git push.
- **Stacked slices (`--stack`):** Writes ordered compiling subdirectories `<dir>/slice-01/`, `<dir>/slice-02/`, … plus the `sace-pr.json` manifest with each slice's `index`, `name`, `dir`, symbols, and file changes in stack order.
- **Dry run (`--dry-run`):** Computes the dependency closure, commit selection, and slice plan without writing to `<dir>`.

### Security & Cross-Platform Path Safety

- **Administrator privilege (`Role::Admin`):** Host-path writes via `--export-dir` require a `Role::Admin` token so `Role::Commit` agents cannot write arbitrary directories on the server host.
- **Cross-platform Windows + POSIX path validation:** Every projected relative path is validated before writing on every OS. SACE fails closed and rejects:
  - Parent-directory traversal (`..`) and absolute paths
  - Windows drive prefixes (`C:`, `D:\`) and UNC / device prefixes (`\\server\share`, `\\?\`)
  - Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, with or without extensions)

Any slice exported on Linux or macOS is guaranteed safe to materialize and open on Windows, and vice versa.

## Related Documentation

- [Repo Configuration (`sace.toml`)](./REPO_CONFIG.md#branch-policy) — `[policy.branches]` schema and commit-time validation
- [SACE Server & Direct SGP Setup](./SGP_SETUP.md) — `sgp` CLI, `sgp pr --export-dir`, and `sgp hook-guard` setup
- [GitHub Workflow](./GITHUB_WORKFLOW.md) — pulling `origin/main` and pushing PRs when forge credentials are configured
- [SACE Agent Template](./SACE_AGENT_TEMPLATE.md) — drop-in `AGENTS.md` / `CLAUDE.md` instructions for parallel agents
- [Architecture](./ARCHITECTURE.md) — system layers, storage, and formal verification catalog
