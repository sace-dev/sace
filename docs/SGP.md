# Symbol Graph Protocol (SGP)

The Symbol Graph Protocol lets clients describe a sequence of SACE graph operations in one request. A pipeline can inspect the graph, stage edits, test the staged snapshot, and commit using the same SACE tools and transaction rules as individual calls.

## Why SGP

In the first real Claude Opus 5.5 A/B run (`20261202-194557-57401b`), SACE passed four of four tasks with zero conflicts. The worktree track passed three of four with three conflicts. SACE spent $5.38 and took 106 turns, compared with $2.60 and 61 turns for worktrees. The roughly 25-tool MCP surface deferred 20–24 tools behind Claude Code's `ToolSearch`, adding 18 lookup calls and 2.16 times the cache-write tokens. The individual transaction, edit, test, and commit tools also required serial round trips. SGP addresses both costs with a one-tool discovery profile and a pipeline that can carry each step's output to later steps. [A/B evaluation #37](https://github.com/sace-dev/sace/issues/37) [Run findings and design #201](https://github.com/sace-dev/sace/issues/201)

## Layer 1 transports

SGP uses the `sgp` MCP tool. Select `--tool-profile sgp` or `SACE_TOOL_PROFILE=sgp` for stdio, or `?profile=sgp` for Streamable HTTP. The SGP profile advertises one tool. On a server with SGP enabled, initialize the MCP session and send a `tools/call` for `sgp` with the pipeline in `arguments`.

The CLI handles the MCP exchange and prints the decoded SACE response as a single JSON value. A failed pipeline exits nonzero. `--file`, `--json`, and stdin are alternative input sources. The CLI defaults to the local daemon, selects a repository from the current directory or `--repo`, and uses the local admin token file unless `--token-file` is supplied. For an explicit `--server`, provide `--token-file`. The URL can be a server origin or a full `/v1/repos/<id>/mcp` endpoint. For HTTPS, set `SACE_CA_PEM` to the trusted CA bundle.

```sh
sace sgp --file pipeline.json --repo sample
sace sgp --json '{"steps":[{"op":"search","query":"parseConfig"}]}'
sace sgp --server https://sace.example --repo sample --token-file ./token < pipeline.json
```

## Pipeline schema

An input object contains `steps` and optionally `tx`. Steps execute in the order given. Each step contains an `op`, an optional unique `id` used for bindings, and operation-specific fields at the same level. Operations that wrap existing MCP tools take the canonical tool arguments for filters, pagination, output limits, and edit metadata.

| `tx` field | Meaning |
| --- | --- |
| `ref` | Target ref. If omitted, use the session’s active ref, initially `main`. |
| `tx_id` | Reuse an open transaction owned by the caller. |
| `auto_rebase` | Defaults to `true`. Lets SGP use `rebase_tx` to recover from a commit conflict when the transaction can be rebased. |
| `auto_abort_on_error` | Defaults to `true`. Requests cleanup when the pipeline stops on an error. |
| `keep_tx_on_error` | Defaults to `false`. Requests keeping staged work in the open transaction for recovery. |

| `op` | Arguments and behavior |
| --- | --- |
| `head` | Return the head commit and snapshot of the active or explicitly requested ref. |
| `branch` | Use `action: "list"` to list refs or `action: "create"` with `name` and `from_ref` to create a ref. Branch creation takes effect immediately and remembers the new ref. To edit it in the same pipeline, put branch creation before the transaction opens. |
| `list` | Canonical `list_containers` filters such as `prefix` and `paths_only`. Use `limit` to cap the returned entries. |
| `search` | Canonical `search_symbols` filters, including `query`. |
| `grep` | Canonical `grep_graph` pattern and filters. Use `prefix` to narrow by path. |
| `callers` | Symbol `target` plus canonical caller options such as `depth`. |
| `split` | Plan a cohesive split for one container (`suggest_split`) via `target` (path or `container_id`). Separates tests, clusters connected symbol groups, and lists cross-cluster visibility boundaries. |
| `read` | `target` or `targets` for symbols. For `scope: "container"`, use `path` or `paths`, `container_id` or `container_ids`, or `target` or `targets`. Containers return an outline unless you pass `bodies: true`. |
| `neighborhood` | Symbol `target` or `targets` plus the canonical neighborhood options. |
| `edit` | Symbol `target` with replacement `body` or exact `old` and `new` text. Use `path` with `old` and `new` for file-level routing. |
| `write_file` | Stage a whole file using `path`, `content`, and optional `overwrite`. |
| `create` | Symbol scope takes `path` or `container_id` and `body`. Container scope uses `scope: "container"` and a `path`. Remaining fields follow the corresponding create tool. |
| `delete` | `target` with symbol or container `scope`. Symbol scope is the default. |
| `rename` | Symbol `target` and `new_name` (set `update_references: false` for metadata-only rename). |
| `imports` | Container `target` with `add` and/or `remove`, or `external_imports` and optional `confirm_clear`. |
| `diff` | Uses `diff_tx` for the open transaction. Explicit `from`, `to`, or `commit_id` selects `diff_refs`. |
| `test` | `cmd` for one shell-free command, or canonical `run_tests` arguments such as `command` plus `args`, `suite`, or compound `commands` and `fail_fast`. |
| `test_status` | Hosted SGP only. Poll the returned `job_id` with optional `wait_ms` up to 20,000. |
| `rebase` | Refresh the open transaction against the current branch head. Inspect any rebase conflicts before retrying a test. |
| `commit` | Optional `message`. Finishes the transaction and must be the last step. |
| `abort` | Discards the transaction and must be the last step. |
| `pr` | Run `export_pr` on the active ref with its canonical options, such as `dry_run`. |
| `merge` | Run `merge_branches` with source `commits`. Pass `target_ref` to override the active branch. |

File-level `edit(path, old, new)` stages a replacement in the one symbol containing the exact `old` text, preserving symbol-level MVCC. When no symbol matches, it can replace a unique slice of the import header. If multiple symbols match, SGP returns `ambiguous_edit_target`. If neither a symbol nor a unique import slice matches, it returns `edit_target_not_found`. Both errors stop the step before it stages a change.

`write_file(path, content, overwrite)` parses the complete content through the canonical language adapter. `overwrite` defaults to `false`, so an existing path is refused unless you opt in. With `overwrite: true`, SACE diffs the parsed file against the staged view and applies the changes through MVCC, preserving untouched symbols. Hosted calls require the Commit role.

Symbol targets accept raw `symbol_id` values, `path::SymbolName`, `path::Type::method`, `path::namespace::name`, and `@sN` handles such as `@s1`. Ambiguous selectors return up to three candidates. Missing names can return up to three fuzzy suggestions. Use a returned selector, handle, or symbol ID to retry.

On hosted HTTP, reuse the same `Mcp-Session-Id` across calls to retain handles and the active ref. The session remembers a successfully selected `tx.ref` or a branch created by SGP. It retains up to 256 handles and evicts the least recently used handle when full. Handle indices increase monotonically and are never reused within the live cache. An evicted handle returns `stale_handle`. Re-read the symbol to get a new handle. The in-memory state resets when the session ends or is rehydrated after cache eviction or server restart.

`test` accepts `cmd: "cargo test -p sace-server"` as shorthand for one executable and its arguments. The parser supports quoting and backslash escapes. It rejects unquoted shell operators and command substitution and executes the resulting arguments directly. Use `commands` to run more than one executable.

A string such as `$found.symbol_ids` substitutes a complete field from an earlier named step and preserves its JSON type. A search can feed all its matched IDs to a read.

```json
{
  "steps": [
    {"id": "found", "op": "search", "query": "parseConfig"},
    {"op": "read", "targets": "$found.symbol_ids"}
  ]
}
```

## Queued hosted tests

If a staged test cannot get a test-lane permit, hosted SGP can queue it. The response includes a `test_barrier` with the job ID and status. The transaction stays open, and SGP defers later steps in the pipeline.

Reuse the same `Mcp-Session-Id`, transaction ID, and job ID to wait for the result and commit.

```json
{
  "tx": {"tx_id": 42},
  "steps": [
    {"op": "test_status", "job_id": "returned-job-id", "wait_ms": 10000},
    {"op": "commit", "message": "Land the tested change"}
  ]
}
```

A passing result must match the staged revision and its branch base. For a stale result, rebase and test the retained transaction again. If the test fails, fix the staged code and submit a fresh test before committing.

## Compound test runs

`run_tests` accepts `commands`, an array of 1–16 command arrays. Each command starts with a non-empty executable name followed by its individual arguments. Omit `command`, `args`, and `suite` when using `commands`. SACE projects the requested `tx_id` or `ref` once using `projection: "auto" | "delta" | "full"`. Commands run in order in that workspace. Each uses the standard environment scrubbing and its own `timeout_ms` and `max_output_bytes` limits.

```json
{
  "tx_id": 42,
  "projection": "delta",
  "commands": [["cargo", "test", "--lib"], ["cargo", "fmt", "--check"]],
  "fail_fast": false
}
```

`fail_fast` defaults to `true`. A failed command ends the run in that mode. With `false`, later commands still run. The report's `commands` array lists each attempted command in order with `command`, `args`, `passed`, `exit_code`, `duration_ms`, `stdout`, `stderr`, `timed_out`, and `truncated`. Top-level `passed` requires all requested commands to pass. The top-level exit code and output summarize the first failure or, on success, the last command. Duration is summed, and the timeout and truncation flags indicate whether any command hit the corresponding limit. Compound runs execute every command in full when `impacted_only` is requested. Runtime-edge recording requires a single command.

## Results, recovery, and authorization

The response has `ok`, `result`, and optional SACE warnings. The result contains completed `steps` with `id`, `op`, and `result`, plus `tx_alive` and a transaction ID when available. On failure, `result.error` carries a machine-readable `code`, the `step_index` and `op` where applicable, a human-readable `reason`, an actionable `fix_hint`, `valid_ops`, and optional underlying `detail`. Use `tx_alive` and `tx_id` to decide whether to retry against the staged transaction or start a new one. A failed test is a failed pipeline step and stops a later commit.

SGP dispatches steps through the canonical SACE operations. The hosted dispatcher must apply the caller's original identity and role to every step, enforce repository and transaction ownership, and preserve lease and durability rules. A search handle or binding resolves a value and grants no additional access. Commit, retry, and auto-rebase still apply normal conflict checks, adapter validation, and repository policy. Test steps inherit the same test authorization and execution controls as `run_tests`.

## Layer 2 roadmap

The proposed `sgp/v1` transport uses a persistent bidirectional WebSocket or HTTP/2 session. Delta frames could carry changed data and handle updates, the server could push contention alerts while transactions are open, and tests could stream output as they run. Layer 1 returns completed step results in one reply.
