# GitHub Collaboration with SACE

This guide covers a public GitHub repository where human teammates merge PRs into `origin/main` while your local agents commit non-stop to SACE `main`. Three refs matter:

| Ref | Owner | Contents |
|---|---|---|
| `origin/main` (Git) | GitHub | Merged PRs from everyone |
| `origin-main` (SACE) | `pull_from_git` only | Read-only mirror of `origin/main`, plus the last-synced Git SHA |
| `main` (SACE) | Your agents | Local work, merged with `origin-main` at the symbol level |

Never commit to `origin-main` yourself, and never run `sync_from_git` directly onto `main`.

The `pull_from_git` operation (#55), export receipts (#56), `merge_branches` / `preview_merge` `resolutions` (#57), ref names such as `origin-main` in `commits` (#54), and the `sace-server git status|pull` CLI with its REST endpoints (#58) are all available. Older builds can use the [manual pull](#manual-pull-without-pull_from_git) below.

## 1. Setup

Clone the repository and register it with `--import`. The import records the Git commit it read, creates the `origin-main` tracking ref, and stores the Git cursor that later pulls start from:

```bash
git clone git@github.com:acme/app.git /abs/path/to/app

~/.sace/bin/sace-server repo register \
  --data-dir ~/.sace/data \
  --id app \
  --root /abs/path/to/app \
  --adapter rust=$HOME/.sace/bin/sace-adapter-rs \
  --adapter markdown=builtin \
  --import --agent setup
```

Start the server and connect your agents as described in [SGP_SETUP.md](./SGP_SETUP.md). Agents use `sgp edit`, `sgp test`, and `sgp commit` on `main`; they never edit the checkout on disk.

## 2. GitHub Repository Settings

Under **Settings → General → Pull Requests**:

- Allow **squash merging** and/or **rebase merging**. Disable merge commits so `main` history stays linear.

Under **Settings → Branches → Branch protection rule** for `main`:

- **Require a pull request before merging.**
- **Require branches to be up to date before merging.** Every PR is then tested against the `origin/main` it will land on, which is the same base SACE exports against.
- **Require linear history.**

## 3. Pull Teammates' Merged PRs

Run this whenever `origin/main` moves. Agents keep committing while it runs; there is no need to pause them.

```bash
sace-server git status --url http://127.0.0.1:8443 --repo app   # what is new on GitHub
sace-server git pull   --url http://127.0.0.1:8443 --repo app   # fetch + sync + merge
```

The token is read from `--token` or `$SACE_TOKEN`, and an `https://` server also needs `--ca <pem>`. `git pull` needs the `commit` (alias `agent`) or `admin` role; `git status` only `read`. The REST pull route only touches the repo's registered `repo_root`. `git pull` also takes `--remote origin`, `--branch main`, `--tracking-ref origin-main`, `--target-ref main`, `--from <sha>` and `--no-fetch`; `git status` takes `--target-ref` and `--tracking-ref`. `git pull` exits `0` when `main` contains `origin/main`, `2` when it stopped on conflicts (each conflicting `symbol_id` is printed to stderr), and `1` on any other error.

For direct REST calls, use `GET /v1/repos/{repo}/git/status` or `POST /v1/repos/{repo}/git/pull`. All pull body fields are optional (`remote`, `branch`, `tracking_ref`, `target_ref`, `from`, `fetch`). For example, pass `{"remote":"origin","branch":"main"}`.

A pull does three things:

1. `git fetch origin` (the fetch itself never touches the working tree).
2. Incrementally imports only the files that changed between the stored cursor and `origin/main` onto `origin-main`, then advances the cursor.
3. Merges `origin-main` into `main` with the symbol-level DAG merge, retrying on contention with active agents.

A pull through `sace-server` (`git pull` / `POST /v1/repos/{repo}/git/pull`) then fast-forwards the registered `repo_root` checkout to the pulled commit, so `run_tests` never overlays the new symbols onto stale files SACE does not model (`.lean`, `.qnt`, fixtures, `Cargo.lock`). It only ever fast-forwards: when the checkout has uncommitted edits to tracked files, is not a fast-forward of the pulled commit, or the pull conflicted or targeted a ref other than `main`, the checkout is left untouched and the skip is reported. After resolving a conflicted pull with `merge_branches`, run `git pull` again so `repo_root` catches up.

The result is a `PullReport`: `fetched`, `tracking_ref`, `target_ref`, `sync` (the incremental import: `git_from`, `git_to`, `changes`, `symbols_written`, `provenance_restored`, ...), `tracking_commit_id`, `merged`, `outcome` (`merged`, `fast_forward`, `up_to_date` or `conflicted`), `merge_commit`, `conflicts` and `cas_retries`, plus `worktree` from `sace-server`: `{ "status": "advanced", "from", "to" }`, `{ "status": "up_to_date", "head" }` or `{ "status": "skipped", "reason" }`. Over REST it is wrapped as `{ "ok": true, "repo": "app", "report": { ... } }`; a conflicted pull answers HTTP `409` with `{ "ok": false, "error": { "code": "merge_conflict", "message": "..." }, "repo": "app", "report": { ... } }`.

### Why same-file edits are not clobbered

Git imports work per file. If a teammate's PR changed `parse()` in `src/lib.rs` and a local agent changed `render()` in the same file, importing `src/lib.rs` straight onto `main` would replace the agent's `render()` with GitHub's older copy.

The mirror avoids that. The whole file lands on `origin-main`, which has no local work to lose. The merge into `main` then compares each symbol against the common ancestor: `parse()` changed only on `origin-main`, `render()` changed only on `main`, so both survive. Only a symbol changed differently on both sides is a conflict. For the same reason, `sync_from_git` refuses to import onto a ref that has local commits the import would overwrite.

## 4. Resolve Same-Symbol Conflicts

If a teammate and an agent both changed the same symbol, the pull still updates `origin-main` but leaves `main` untouched and returns the conflict:

```json
{
  "merged": false,
  "outcome": "conflicted",
  "conflicts": [
    { "SymbolConflict": { "symbol_id": "sym_src_lib__parse", "competing_commits": ["<main commit>", "<origin-main commit>"] } }
  ]
}
```

Read both sides:

```json
{ "name": "read_symbol", "arguments": { "symbol_id": "sym_src_lib__parse", "ref": "origin-main" } }
{ "name": "read_symbol", "arguments": { "symbol_id": "sym_src_lib__parse", "ref": "main" } }
```

Write one body that keeps both changes, check it with `preview_merge` (`"commits": ["main", "origin-main"]` plus the same `resolutions`), then merge:

```json
{
  "name": "merge_branches",
  "arguments": {
    "commits": ["origin-main"],
    "target_ref": "main",
    "resolutions": { "sym_src_lib__parse": "pub fn parse(input: &str) -> Result<Ast, Error> { ... }" }
  }
}
```

The current head of `target_ref` is always included as a parent, so the merge lands one commit whose parents are `main` and `origin-main`. It fails without moving `main` if any conflict is left unresolved, if a resolution names a symbol that was not in conflict, or if the resolved body does not pass validation. Agents with open transactions on the old `main` call `rebase_tx` and continue.

## 5. Export PRs Back to GitHub

Always export against `origin-main`. The diff is then exactly what your agents did on top of what GitHub already has, so a PR never reverts a teammate's merged work. Pull first so `origin-main` matches the `origin/main` you branch from.

Single PR, written into a branch of the checkout:

```bash
git -C /abs/path/to/app fetch origin
git -C /abs/path/to/app switch -c agents/parser-speedup origin/main
```

```json
{
  "name": "export_git",
  "arguments": {
    "out_dir": "/abs/path/to/app",
    "ref": "main",
    "surgical": true,
    "base_ref": "origin-main"
  }
}
```

```bash
git -C /abs/path/to/app commit -am "Speed up parser"
git -C /abs/path/to/app push -u origin agents/parser-speedup
```

`surgical: true` writes only the files whose symbols changed and splices the new declarations into the existing files, so comments and formatting outside those symbols stay byte-identical.

Stacked PRs, split into dependency-closed slices that each build on their own:

```json
{
  "name": "slice_pr",
  "arguments": {
    "base_commit": "origin-main",
    "target_commit": "main",
    "materialize": {
      "mode": "git",
      "repo": "/abs/path/to/app",
      "base_rev": "origin/main",
      "branch_prefix": "agents/parser"
    }
  }
}
```

Push the branches and open PRs `agents/parser/1` into `main`, `agents/parser/2` into `agents/parser/1`, and so on.

For stacks exported with `export_pr` and `stack: true`, use the branch and base names in the export report. Each branch ends in a hash of the slice's sorted symbol IDs, or its container IDs for a metadata-only slice. Inserting, removing, or reordering other slices keeps the branch name for a slice with the same IDs.

The default stack prefix stays stable for a moving target ref or an agent selection. An explicit commit selection gets its own prefix based on the set of commits. Set a consistent `branch_prefix` to keep the same stack namespace while changing the selected commit set.

Existing numbered `export_pr` branches and PRs stay in place. Re-exporting creates branches with stable IDs, so review and supersede any numbered PRs separately. The `slice_pr` materialization example above still uses numbered branches.

## 6. After GitHub Merges Your PR

A squash or rebase merge creates a new Git commit, so the re-imported symbols on `origin-main` do not share history with the SACE commits you exported. Your agents may also have kept editing the same symbols since the export.

`export_git` and `slice_pr` (when it materializes slices) record a receipt for every exported symbol version. When the next pull re-imports a symbol, SACE compares it against the receipts:

| What GitHub merged | Local `main` since export | Result |
|---|---|---|
| Your exported version, unchanged | Agent edited it again (`v2`) | Recognised as your own `v1`. `v2` wins with no conflict. |
| Your exported version, unchanged | No further edits | Identical versions. No conflict. |
| A reviewer edited it on GitHub | Agent edited it again | Treated as new work. `SymbolConflict`; resolve as in section 4. |
| A reviewer edited it on GitHub | No further edits | The reviewer's version merges into `main`. |

The receipt only matches when the merged bytes are identical to what was exported. Any change made on GitHub, even whitespace, fails closed as a conflict rather than being silently replaced by the local version.

## Manual Pull Without `pull_from_git`

To run the steps one at a time (or on builds without `pull_from_git`):

```bash
git -C /abs/path/to/app fetch origin
```

```json
{ "name": "sync_from_git", "arguments": { "repo": "/abs/path/to/app", "to": "origin/main", "target_ref": "origin-main" } }
{ "name": "merge_branches", "arguments": { "commits": ["origin-main"], "target_ref": "main" } }
```

`sync_from_git` starts from the Git cursor recorded for `origin-main` when `from` is omitted and advances it to `to`. If `merge_branches` reports a conflict, resolve it with `resolutions` as in section 4.

