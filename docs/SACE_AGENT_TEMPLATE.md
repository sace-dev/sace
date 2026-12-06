## Use SACE for agent work

- Start agents in the existing project workspace. Use `sgp` for repository reads, searches, edits, tests, and commits. Never create a Git worktree or request worktree isolation.
- Assign parallel agents by role or goal on one shared SACE branch. Do not partition by file or folder or pre-audit the work for collisions.
- Reuse existing symbols at HEAD and start with shared interfaces. Commit small compiling slices often so symbol-level MVCC and caller validation surface overlaps early.
- Work directly on SACE `main` by default. Use distinct `SACE_AGENT` and `SACE_SGP_SESSION` values. Batch exploration and use `sgp edit`, `sgp test --impacted-only`, and `sgp commit` for small changes.
- If the branch advances while you work, run `sgp tx rebase` and resolve the reported symbol overlaps before committing.
- Run `sgp diff <wave-start>..main --seam-signals` for the post-wave check. If `needs_consolidation` is true, have one agent review the flagged symbols and their callers. Run `sgp pr` when the changes are ready for a pull request.

Pass `--no-agent-md` to `sace up` or `sace connect` to skip creating or updating agent instructions.