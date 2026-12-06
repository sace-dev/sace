## Use SACE for agent work

- Start agents in the existing project workspace. Use `sgp` for repository reads, searches, edits, tests, and commits. Never create a Git worktree or request worktree isolation.
- Assign parallel agents by role or goal directly on SACE `main`. Do not partition by file or folder or pre-audit the work for collisions.
- Reuse existing symbols at HEAD and start with shared interfaces. Commit small compiling slices often so symbol-level MVCC and caller validation surface overlaps early.
- Work directly on SACE `main` by default (`policy.main_first` denies routine `create_branch` for `Role::Commit` tokens; branches are reserved for the 4 sanctioned `BranchReason` exceptions). Use distinct `SACE_AGENT` and `SACE_SGP_SESSION` values. Batch exploration and use `sgp edit`, `sgp test --impacted-only`, and `sgp commit` for small changes.
- If `main` advances while you work, run `sgp tx rebase` and resolve the reported symbol overlaps before committing.
- Run `sgp diff <wave-start>..main --seam-signals` for the post-wave check. If `needs_consolidation` is true, have one agent review the flagged symbols and their callers. Run `sgp pr` (or `sgp pr --export-dir <dir>` for credential-free local/stacked export) when the changes are ready for a pull request. See [MAIN_FIRST_WORKFLOW.md](./MAIN_FIRST_WORKFLOW.md).

Pass `--no-agent-md` to `sace up` or `sace connect` to skip creating or updating agent instructions.

## Optional: 3-Stage Red-Team Review Pipeline

Teams adopting SACE can opt into the 3-stage **Blind Red-Team → Hot-Context SACE Fixer → Fresh Round 2 Verifier** review gate ([`REVIEW.md`](../REVIEW.md) §2) with zero manual boilerplate:

```bash
# Add the opt-in Red-Team pipeline rule block to repo agent MDs and install the /sace-red-team skill
sace connect --red-team

# Generate harness-agnostic prompt templates for each stage
sace agent template reviewer   # Stage 1: blind, fresh-context, read-only Red-Team reviewer
sace agent template fixer      # Stage 2: hot-context, SACE-only (sgp) promote-to-fixer (only on BLOCK)
sace agent template verifier   # Stage 3: fresh-context, read-only Round 2 verifier (scope-locked, max 2 rounds)
```

- **Stage 1 (Blind Reviewer):** reviews `sgp diff <base>..<head>` (or `git diff origin/main...HEAD`) in a fresh, read-only context without being told it may become the fixer; blocks only on concrete proof-of-harm (`file:line` citations and counterexamples).
- **Stage 2 (Hot-Context SACE Fixer, on `BLOCK`):** replies directly to that same Stage 1 reviewer to fix every blocker at its root exclusively via `sgp` (fanning out parallel SACE sessions across modules as needed, never raw disk edits).
- **Stage 3 (Fresh Round 2 Verifier):** launches a brand-new read-only reviewer, scope-locked to verifying each Round 1 blocker was fixed cleanly with no regressions (max 2 rounds total).
