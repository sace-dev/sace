# SACE Server & Direct SGP Setup

`sace-server` serves one or more repositories over direct HTTP SGP (`POST /v1/sgp` and `POST /v1/repos/{repo}/sgp`), REST, SSE `/events`, `GET /v1/health/diagnostics`, and Prometheus `/metrics` from a single lightweight process (~12 MB idle RAM).

Working with teammates on GitHub? After setup, follow [GITHUB_WORKFLOW.md](./GITHUB_WORKFLOW.md) to pull merged PRs and export your own. For pipeline step schemas and grammar, see [SGP.md](./SGP.md).

## Use the `sace` CLI

To install from a source checkout, run `cargo install --path crates/sace-server --bin sace --locked`. To build without installing, run `cargo build --release -p sace-server --bin sace --bin sgp` and put the binaries on your PATH.

```bash
sace up .
sace up https://git.example.com/team/project.git --token-env GIT_TOKEN
sace status --json
sace doctor --json
```

`sace up` starts the local daemon as needed and imports each new checkout through the live repository endpoint. It reuses an existing registration for the same checkout. The CLI detects installed language adapters and uses built-in adapters and text fallback for the remaining files. Install sidecars in `~/.sace/bin` or on your PATH.

For HTTPS Git authentication, use a Git credential helper, `--token-env`, or `--prompt`. SACE stores supplied credentials in `~/.sace/credentials.json`; SSH URLs use your Git and SSH setup. For a clean checkout with an `origin` remote, `sace up` enables automatic sync of `origin/main`; use `--auto-sync-secs` to change its interval. `sace status` shows the latest result and conflicts.

The managed block in `AGENTS.md` and `CLAUDE.md` instructs parallel agents to use `sgp` against the repository's `sace-server` without creating Git worktrees.

```bash
sace share --repo project
```

Send the printed `sace join "sace://…"` command privately to the teammate who needs access. The command includes their repository token and the SHA-256 fingerprint of the server certificate. On the other computer, run it from the project directory. The CLI checks the certificate fingerprint before sending the token and stores the verified remote in `~/.sace/remotes.toml`.

`sace init` is an alias for `sace up`. `status` and `doctor` emit JSON, and `sace up --json` returns the repository id and checkout path. Unknown commands exit with code 2, and command failures exit with code 1.

`sace down` drains and stops the local daemon. `sace server --help` lists the legacy server commands.

## 1. Build & Register a Repository

```bash
cargo build --release -p sace-server
cargo build --release --manifest-path adapters/rs/Cargo.toml
(cd adapters/ts && npm ci && npm run build)

mkdir -p ~/.sace/bin ~/.sace/data ~/.sace/logs
cp target/release/sace-server target/release/sace target/release/sgp ~/.sace/bin/
cp adapters/rs/target/release/sace-adapter-rs ~/.sace/bin/

~/.sace/bin/sace-server repo register \
  --data-dir ~/.sace/data \
  --id myrepo \
  --root /abs/path/to/myrepo \
  --adapter rust=$HOME/.sace/bin/sace-adapter-rs \
  --adapter typescript=$(which node),/abs/path/to/sace/adapters/ts/dist/index.js \
  --adapter python=$(which python3),-B,/abs/path/to/sace/adapters/py/sace_adapter_py.py \
  --adapter markdown=builtin \
  --import --agent setup
```

For repositories with custom layouts or test suites, commit a sparse `sace.toml` and register `config=builtin` (see [REPO_CONFIG.md](./REPO_CONFIG.md)).

### Pinned adapter bundles

`repo register`, `repo add-adapter`, and their REST equivalents (`POST /v1/repos`, `POST /v1/repos/{repo}/adapters`) copy every stdio adapter's bundle into the data dir as `<data-dir>/adapters/<lang>@<hash16>/` and record the command rewritten to run that copy, plus a `pins` entry (SHA-256 `hash`, `source_command`, `source`, `bundle`) in `registry.json`. Rebuilding, pulling, or switching branches in the checkout you registered from no longer changes the adapter a running server, a respawned sidecar, or a restarted server uses.

- **What is copied:** for `<interpreter> <script>`, the script's package directory when the script's directory or its parent holds a `package.json`, `composer.json` or `pyproject.toml` (so `adapters/ts` is pinned with `dist/`, `package.json` and `node_modules/`); otherwise the script alone (the stdlib-only Python adapter). For a program given by path (`~/.sace/bin/sace-adapter-rs`), the binary itself. The interpreter is never copied. Symlinks and Windows junctions are followed and copied as real files, and `.git` is skipped.
- **Inspect:** `sace-server repo show --data-dir <dir> --id <repo>` prints each adapter's pin `state`: `pinned`, `source-changed` (still running the pinned build), `source-missing`, `pin-missing` or `pin-modified` (the pinned copy is gone or was edited), `unpinned`, `not-pinnable` (a program found on `PATH`), or `builtin`.
- **Promote a new build:** `sace-server repo pin --data-dir <dir> --id <repo> [--language <lang>]...` re-pins from each adapter's `source_command`. A running `serve` hot-swaps the repo's sidecars within seconds (or at once via `POST /v1/admin/reload`), with no restart. Old pins are never rewritten or deleted, because a running process may still execute them; remove unused `<lang>@<hash>` directories by hand once nothing runs them.
- **Registries written before pinning** keep working: their adapters run unpinned from the recorded paths, and `serve` prints one startup warning per unpinned adapter. Adopt pinning with `repo pin`; nothing is migrated automatically.
- **Opting out:** pass `--no-pin` to `repo register` / `repo add-adapter`, for example while developing an adapter and wanting every rebuild picked up.

Mint a scoped Bearer token (saved once; never commit tokens to Git):

```bash
~/.sace/bin/sace-server token create \
  --data-dir ~/.sace/data \
  --agent agent-1 \
  --role commit \
  --repo myrepo
```

## 2. Run `sace-server`

Local loopback HTTP (behind Bearer auth):

```bash
~/.sace/bin/sace-server serve \
  --bind 127.0.0.1:8443 \
  --data-dir ~/.sace/data \
  --insecure-http \
  --workers 4 \
  --lease-ms 3600000
```

For networked / multi-VM deployments, replace `--insecure-http` with `--cert cert.pem --key key.pem` (and optionally `--client-ca ca.pem` for mTLS).

The server sweeps abandoned test targets and scratch directories in the background on startup
and every 900 seconds. Set `SACE_SCRATCH_SWEEP_SECS=0` to run only the startup sweep, or set a
positive number of seconds to change the interval. Set `SACE_KEEP_TEST_TARGET_ON_EXIT=1` to
keep this process's test targets on graceful shutdown. Admins can also run `gc_sweep`
to sweep abandoned scratch directories on demand and see the report under `scratch`.

### Compile / test admission budget

`commit` / `preview_tx` validation and `run_tests` share one process-wide memory budget. Each job
reserves a fixed weight. When the budget can't cover a job, `POST /v1/sgp` refuses it at once
with HTTP `429` and a `Retry-After` header (in seconds). The body has `result.error.code` set to
`budget_full` (or `pressure_red`) and `result.error.retry_after_ms`. The scheduler's own fields
(`reason`, `used_mb`, `limit_mb`, `retry_after_secs`, `retry_after_ms`) stay under
`result.error.detail`. Nothing is queued server-side, except `run_tests { queue_on_busy: true }`
on a transaction.

| Knob | Default | Meaning |
| --- | --- | --- |
| `--memory-budget-mb` / `SACE_MEMORY_BUDGET_MB` | `min(70% of host RAM, 80% of the cgroup memory limit)`, 4096 when neither can be read | Static budget in MiB; the flag wins over the variable. Memory pressure lowers the effective budget below it at runtime. |
| `SACE_TEST_WEIGHT_CARGO_MB` | `2048` | Reservation of a `cargo` / `cargo-*` test run. |
| `SACE_TEST_WEIGHT_JVM_MB` | `3072` | Reservation of a JVM build tool, Quint or Lean / `lake` test run. |
| `SACE_TEST_WEIGHT_LIGHT_MB` | `256` | Reservation of any other test run. |
| `SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS` | `60000` | `run_tests` timeout when the caller passes no `timeout_ms`. |
| `SACE_RUN_TESTS_MAX_TIMEOUT_MS` | `300000` | Ceiling for any requested `timeout_ms`. |

The budget and weight variables must be positive integers of MiB (`_` separators are allowed).
An invalid value stops `serve` at startup. Weights are capped at 1 TiB, and at admission each is
also capped at the static budget, so a single job can always run alone. A `commands` batch
reserves the heaviest configured weight among its commands. Example: a 5120 MiB
budget fits two default Cargo runs at a time. Setting `SACE_TEST_WEIGHT_CARGO_MB=1024` lets five
run at once. The budget, effective budget and per-lane `429` counts are exported on `GET /metrics`
as `sace_memory_budget_*` and `sace_admission_rejected_total`.

### Container image

`docker build .` builds the default runtime image: `sace-server` on `debian:bookworm-slim`, with no
language toolchains. `run_tests` children run inside the server's container. To run test commands
that need verification toolchains, build the opt-in `sandbox` target:

```bash
docker build --target sandbox -t sace-server:sandbox .
```

It adds the following, all on `PATH` (`/usr/local/bin`, `/usr/local/cargo/bin` and the
`CARGO_HOME` bin dir, plus the standard system dirs):

- `z3` (Debian bookworm package).
- `rustc` / `cargo` 1.96.0, matching `rust-toolchain.toml`, with `gcc` / `libc6-dev` for linking.
- OpenJDK 17 and `kotlinc` (Kotlin 2.5.0 release zip, SHA-256 verified at build time).
- `naga` (`naga-cli` 31.0.1, built with `cargo install --locked`).

Override the pins with `--build-arg KOTLIN_VERSION=... --build-arg KOTLIN_SHA256=...` and
`--build-arg NAGA_CLI_VERSION=...`. `CARGO_HOME` is under the `/var/lib/sace` volume, so the
registry cache persists. `RUSTUP_HOME` (`/usr/local/rustup`) is owned by the runtime user, so a
tested repository's own `rust-toolchain.toml` can install its toolchain.

## 3. Direct HTTP SGP Endpoint

Send a pipeline JSON object to one of these endpoints:

- **Repo-scoped:** `POST /v1/repos/{repo}/sgp`
- **Top-level:** `POST /v1/sgp` (pass `"repo": "<id>"` in the JSON body or `?repo=<id>`, or omit when a single repository is registered)

### Headers

| Header | Required | Purpose |
| --- | --- | --- |
| `Authorization: Bearer <token>` | yes | Scoped RBAC token (`read`, `commit`, or `admin`) |
| `Content-Type: application/json` | yes | SGP pipeline JSON object |
| `X-Sace-Session: <id>` | optional | Stable session identifier (or `"session_id"` in the body); enforces transaction ownership (`403` on cross-session `tx_id` aliasing) and stale-contract warnings |
| `X-Sace-Client: <name>` | optional | Sub-agent label for `/v1/status` presence (or `"client_name"` in the body) |
| `Idempotency-Key: <key>` | optional | Deduplicates retried mutations across network drops or `429` backpressure |

### Example Request

```bash
curl -sS -X POST http://127.0.0.1:8443/v1/repos/myrepo/sgp \
  -H "Authorization: Bearer $SACE_TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Sace-Session: agent-1" \
  -H "Idempotency-Key: edit-001" \
  -d '{
    "tx": { "ref": "main" },
    "steps": [
      { "op": "edit", "target": "src/config.rs::parse_config", "old": "todo!()", "new": "Ok(Config::default())" },
      { "op": "preview" },
      { "op": "commit", "message": "Implement parse_config" }
    ]
  }'
```

### Backpressure & Diagnostics

- Under compiler-pool or test-slot saturation, `POST /v1/sgp` returns HTTP `429 Too Many Requests` with a `Retry-After` header and a structured JSON body (`retry_after_ms`, `pressure_level`, `tx_alive`) so clients can back off and retry with the same `Idempotency-Key`.
- `GET /v1/health/diagnostics` exposes live server pressure, queue depth, active compiler workers, and test-slot utilization.

## 4. Native `sgp` CLI

`sgp` sends SGP verbs directly to `POST /v1/repos/{repo}/sgp` and streams live progress heartbeats to stderr during long builds and tests:

```bash
export SACE_AGENT=agent-1
export SACE_SGP_SESSION=agent-1

sgp grep 'fn parse_config'                # also: search, list, callers, split
sgp read crates/app/src/config.rs::parse_config
sgp split crates/app/src/config.rs        # plan cohesive module split + visibility boundaries
sgp rename crates/app/src/config.rs::parse_config parse_app_config [--metadata-only]
sgp edit crates/app/src/config.rs::parse_config <<'CODE'
pub fn parse_config(text: &str) -> Result<Config, Error> {
    toml::from_str(text).map_err(Error::from)
}
CODE
sgp test --impacted-only -- cargo test    # or: sgp test --suite unit --impacted-only
sgp diff
sgp commit -m "Parse config with toml"
sgp pr                                    # cut & push a clean PR off main
sgp pr --export-dir ./out/pr-feature --title "feat: parse config"   # credential-free local export
sgp pr --stack --export-dir ./out/pr-stack                          # stacked local slices (slice-01/, slice-02/, ...)
sgp pr --commits <c1,c2> --export-dir ./out/pr-slice                # explicit dependency-closed commit subset
sgp pr --agent agent-1 --export-dir ./out/pr-agent-1                # filter by authoring agent
sgp pr --export-dir ./out/pr --dry-run                              # preview slice plan without writing
```

- **Sticky transaction on `main`:** the first write opens a transaction on `main`, and subsequent `edit`, `write-file`, `rename`, `move`, `test`, `diff`, and `commit` commands in the same session attach to it automatically. Set distinct `SACE_AGENT` and `SACE_SGP_SESSION` values per parallel agent.
- **Main-first branch policy (`[policy.branches]`):** `Role::Commit` tokens are denied routine `create_branch` calls by default (`POLICY_DENIED`, `rule_id: "policy.main_first"`, HTTP `403`). Branches are reserved for the 4 sanctioned `BranchReason` exceptions (`experiment`, `breaking_migration`, `release`, `quarantine`); see [MAIN_FIRST_WORKFLOW.md](./MAIN_FIRST_WORKFLOW.md).
- **Credential-free local PR export (`sgp pr --export-dir`):** materializes clean, compiling single or stacked (`--stack`) slices plus a `sace-pr.json` manifest to a local directory with zero server Git credentials. Host-path export requires `Role::Admin` and enforces strict Windows + POSIX path safety (rejecting `..`, drive/UNC prefixes, and Windows reserved device names `CON`/`PRN`/`AUX`/`NUL`/`COM1`–`9`/`LPT1`–`9`).
- **Pipelines:** pipe multi-step JSON to `sgp run` on stdin (see [SGP.md](./SGP.md)).
- **Remote servers:** pass `--server <url>` with `--token`, `--token-file`, or `$SACE_TOKEN` (and `$SACE_CA_PEM` for a custom CA).
- **Busy test lane:** `sgp test` waits out transient `budget_full` / `pressure_red` refusals with backoff (never sooner than the server's `retry_after_ms`, up to 30s apart), printing `test lane busy (budget_full), waiting 4s... (attempt 3, 42s elapsed)` to stderr. `--wait <secs>` (else `$SACE_SGP_TEST_WAIT_SECS`, else 600) bounds the total wait; `--wait 0` fails fast. The staged transaction stays open while waiting.
- **Network timeouts:** connecting (TCP + TLS) is bounded by `$SACE_HTTP_CONNECT_TIMEOUT_SECS` (default 10), each request/response by `$SACE_HTTP_READ_TIMEOUT_SECS` (default 300; `GET`s and quick `sgp` calls) or `$SACE_HTTP_LONG_READ_TIMEOUT_SECS` (default 3600; `test`, `commit`, `preview`, `run`, `pr`, refactors, `--validate` and mutating REST calls). Against a remote server, failures before the request was sent (refused, no route to host, connect timeout) are retried 3 times; a request that may have reached the server is never retried unless it is a read-only `GET` that lost its connection. A rejected TLS certificate (host-name mismatch, unknown CA, expired) fails at once with a fix hint. Errors say whether the staged transaction is unaffected or the outcome is unknown (check `sgp tx list` / `sgp tx show <id>` and `sgp diff`).
- **Typos and Git habits:** an unknown command or option suggests the closest real one, and Git words map to their `sgp` equivalent (`sgp status` → `sgp diff`, `sgp cat` → `sgp read`, `sgp diff --stat` lists the flags `sgp diff` accepts).

## Onboard Repositories Dynamically over HTTPS

A running `sace-server` onboards new repositories over `POST /v1/repos`, with no CLI access to its data dir and **no restart or reload**. This is the HTTPS equivalent of `sace-server repo register --adapter ... --import` from [§1](#1-build--register-a-repository): the repo is served by the very next request, over REST and direct HTTP SGP alike.

```bash
curl -sS https://sace.example:8443/v1/repos \
  --cacert ca.pem \
  -H "Authorization: Bearer $SACE_ADMIN_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{
    "repo_id": "myrepo",
    "repo_root": "/abs/path/to/myrepo",
    "adapters": [
      "python=/usr/bin/python3,-B,/abs/path/to/sace/adapters/py/sace_adapter_py.py",
      "markdown=builtin",
      "config=builtin",
      "sql=builtin"
    ],
    "import": true
  }'
```

Request body (unknown fields are rejected, so adapters can only arrive as validated `adapters` routes):

| Field | Required | Meaning |
| --- | --- | --- |
| `repo_id` | yes | 1–128 chars of `[A-Za-z0-9._-]`, not starting with `.`; unique ignoring ASCII case. |
| `repo_root` | with `import` | Absolute path of an existing checkout **on the server host**; canonicalized (symlinks and `..` resolved) before it is stored. |
| `adapters` | no | Adapter routes in the exact CLI `--adapter` syntax (one shared parser): `<lang>=builtin` for an in-process adapter (`markdown`, `css`, `html`, `config`, `sql`), `<lang>=<program>[,<arg>...]`, or `<lang>=["<program>","<arg>",...]` when an argument contains a comma. Persisted in `registry.json`; omitted = the server's default adapters. |
| `import` | no (default `false`) | Import `repo_root` as the root `main` commit (authored by the calling token's agent) before answering. The repo is registered only once the import succeeded. |
| `async_import` | no (default `false`) | Implies `import`: answer `202 Accepted` at once and import in the background. |

A synchronous import answers `201 Created`:

```json
{
  "ok": true,
  "repo_id": "myrepo",
  "imported": true,
  "symbols": 6873,
  "containers": 412,
  "commit_id": "9f3c…",
  "status_url": "/v1/repos/myrepo/import-status"
}
```

The import runs on the blocking pool, so the other repositories keep serving while a large checkout is parsed. With `async_import`, poll `GET /v1/repos/{repo}/import-status` (`Read` token) until `import.state` is `succeeded` (with `symbols`, `containers`, `commit_id`) or `failed` (with `error`). A failed import is rolled back: nothing is registered, and the same `POST` can be retried once the cause is fixed.

Errors (envelope `{ "ok": false, "error": { "code", "message" } }`):

| Status | When |
| --- | --- |
| `400 bad_request` | Malformed JSON or `repo_id`, an unknown field, a malformed adapter route (missing `=`, empty language or command, invalid JSON argv, a language routed twice), `import: true` without `repo_root`, or a `repo_root` that is relative, missing or not a directory. |
| `401 unauthorized` | Missing or unknown Bearer token. |
| `403 forbidden` | The token is not `admin` (decided before the body is parsed), its repo scope grants neither `*` nor `repo_id`, or an `adapters` route is a stdio command (anything but `<lang>=builtin`: it runs a program on the server host) and the token is not granted on every repo (`*`). |
| `409 conflict` | `repo_id` is already registered (ignoring ASCII case), its database already has a `main` ref, or an import of it is already running. |
| `422 import_failed` | The adapters could not import `repo_root` (e.g. an unknown `<lang>=builtin` or a sidecar that fails to start); nothing was registered. |

Then point `sgp` or direct HTTP callers at `POST /v1/repos/myrepo/sgp` as described in [Direct HTTP SGP Endpoint](#3-direct-http-sgp-endpoint). The real HTTPS onboarding test in [`server_e2e.rs`](../crates/sace-server/tests/server_e2e.rs) covers live registration, registry persistence, error responses, and an immediate SGP edit and commit.

## Pull changes from GitHub

Use `sace-server git pull` to update the `origin-main` tracking ref and merge it into SACE `main` at symbol granularity. [GitHub workflow](./GITHUB_WORKFLOW.md) shows the CLI and REST calls, reports, and conflict recovery.

## Add a Language Adapter to a Live Repository

Register a new adapter on a repository that is already being served and promote, in place, every container whose path it claims (for example files tracked as opaque `text` documents since Day 0; see the [Collaborator Playbook](./WRITING_AN_ADAPTER.md#collaborator-playbook-adding-a-new-language-adapter-without-split-brain)). No restart, no re-import, no history loss.

### REST: `POST /v1/repos/{repo}/adapters`

```bash
curl -sS -X POST https://sace.example:8443/v1/repos/myrepo/adapters \
  --cacert ca.pem \
  -H "Authorization: Bearer $SACE_ADMIN_TOKEN" -H 'content-type: application/json' \
  -d '{"adapters": ["sql=builtin"], "promote": true}'
```

Request body (unknown fields are rejected):

| Field | Type | Meaning |
|---|---|---|
| `adapters` | array of strings | Adapter specs to add (1 to 16). Exactly one of `adapters` / `adapter` is required. |
| `adapter` | string | A single adapter spec. |
| `promote` | bool, default `true` | Promote matching containers on `main`. `false` only registers the adapter (new files at its paths route to it). |
| `agent_id` | string, optional | Author of the promotion commit (default: the token's agent). |

Adapter specs use the same syntax as `--adapter`: `lang=builtin` (`markdown`, `css`, `html`, `config`, `sql`), `lang=program[,arg...]`, or `lang=["program","arg",...]` (JSON argv, for paths or arguments containing commas). Languages match `[A-Za-z0-9][A-Za-z0-9._+-]{0,63}`.

Successful response (`200`):

```json
{
  "ok": true,
  "repo_id": "myrepo",
  "adapters_added": [{ "language": "sql", "command": ["builtin"] }],
  "adapters": [
    { "language": "text", "command": ["/opt/sace/bin/sace-text-adapter"] },
    { "language": "sql", "command": ["builtin"] }
  ],
  "promoted_containers": [{
    "path": "db/schema.sql", "from_language": "text", "to_language": "sql",
    "old_container_id": "ctr_text_db_schema_sql", "new_container_id": "ctr_sql_db_schema_sql",
    "symbols_removed": 1, "symbols_created": 3, "bytes": 412
  }],
  "symbols_created": 3,
  "commit_id": "9f2c..."
}
```

`commit_id` is `null` when nothing needed promotion (no candidate container, or `"promote": false`).

RBAC and errors (checked in this order; every non-`200` leaves `registry.json`, the live routers and `main` untouched):

| Status | `error.code` | When |
|---|---|---|
| `401` | `unauthorized` | Missing, invalid, expired or revoked Bearer token (checked before the body is read). |
| `403` | `forbidden` | Token is not `admin`, or not granted on `{repo}` (checked before the body is read); or a spec runs an external program (any non-`builtin` adapter) and the token is not granted on every repo (`*`). |
| `400` | `bad_request` | Malformed JSON / unknown field, both or neither of `adapters` / `adapter`, empty or more than 16 specs, malformed spec, unknown builtin, duplicate language, invalid `agent_id`. |
| `404` | `not_found` | `{repo}` is not registered. |
| `409` | `conflict` | A requested language is already registered on `{repo}`; another promotion of `{repo}` is running; or a candidate container changed on `main` while the promotion was being validated (retry). |
| `422` | `promotion_failed` | The new adapter failed to spawn or answer its startup probe, failed to import a candidate, reported a diagnostic, or did not project a candidate byte-for-byte. `error.path` names the container (or `adapter:<lang>` for a spawn failure) and `error.reason` the cause (e.g. ``byte-exact gate: `db/schema.sql` differs at byte 1834``). |

How a promotion runs: the new adapter is spawned alone (rooted at a private `0700` scratch dir) and inside the repo's full router set (the commit guard plus one per compiler worker), and every stdio sidecar must answer a startup probe; candidate bytes are read from the SACE snapshot (never from the host checkout), imported, validated and re-projected; then ONE commit lands on `main` (opaque symbols tombstoned with a `sym_ver` bump, AST symbols created), a write-ahead journal (`{data_dir}/{repo}.promotion.json`) covers the window until `registry.json` is rewritten atomically (`0600` temp file, fsync, rename, directory fsync), and the open repo handle's adapter routers are hot-swapped in place. Open transactions on other files keep committing; a transaction that edited a promoted file before the promotion is refused with a conflict. A crash at any step is recovered on the next start (the journal is rolled forward if its commit landed, otherwise discarded). The promotion commit is published on `/v1/repos/{repo}/events`.

### CLI: `sace-server repo add-adapter`

The same parser and promotion engine, run directly against the data dir (local file access is the authorization):

```bash
~/.sace/bin/sace-server repo add-adapter \
  --data-dir ~/.sace/data \
  --id myrepo \
  --adapter sql=builtin \
  --adapter 'go=["/opt/sace/bin/sace-adapter-go","--stdio"]' \
  --agent ops
```

`--no-promote` registers without promoting; `--agent` sets the commit author (default `sace-server`). The command prints the same JSON fields as the REST response plus the `registry` path, and exits non-zero (nothing mutated) on any of the errors above. A running `serve` notices the changed `registry.json` within a few seconds (or at once via `POST /v1/admin/reload`) and hot-swaps the repo's adapters without a restart.

## Runtime Health Check (`doctor --runtime`)

Before an agent starts work, it can confirm the whole runtime path in a few seconds and gate on the exit code:

```bash
SACE_TOKEN=<token> ~/.sace/bin/sace-server doctor --runtime \
  --url http://127.0.0.1:8443 --repo myrepo \
  --data-dir ~/.sace/data --min-role commit
```

```
ok   server    http://127.0.0.1:8443 healthy (1 repo(s), 2 token(s))
ok   sgp       POST /v1/repos/myrepo/sgp head + branch list (server 0.1.0)
ok   token     role commit on `myrepo`
warn git       `main` contains `origin-main` (git 80905207aa08), 0 SACE commit(s) ahead; the remote moved to 1f2e3d4c5b6a since the last pull
               fix: sace-server git pull --url <url> --repo myrepo (or check the scheduled sync job)
ok   repo_root clean at the last pulled commit 80905207aa08
ok   adapters  all start; text=builtin, typescript=pinned
ok   path_headroom worst-case projected path 103 chars (no 260-char MAX_PATH limit on this OS)
ok   run_tests `git --version` passed in the sandbox (71 ms)
sace doctor --runtime: `myrepo` is healthy
```

| Check | Passes when | Fails when |
|---|---|---|
| `server` | `GET /healthz` and `/readyz` answer | the server is down, or `--url` / `--ca` is wrong |
| `sgp` | a direct `POST /v1/repos/{repo}/sgp` call completes `head` + `branch` list | the token is bad or revoked, the repo is unknown, or the SGP pipeline errors |
| `token` | the `X-Sace-Role` response header reports a role at least `--min-role` (default `read`) | the role is lower |
| `git` | `origin-main` exists, `main` contains it, and it matches the remote's `HEAD` (`git ls-remote` in `repo_root`) | `main` lost `origin-main` (a pull did not merge), or a Git checkout was never pulled (a remote that moved, or no remote / an unreachable one, is a `warn`) |
| `repo_root` | the host checkout is at the last pulled Git commit (what `run_tests` scaffolds from) | it is elsewhere or missing (tracked host edits are a `warn`) |
| `adapters` | every adapter starts and answers its probe; stdio adapters are pinned ([§1](#pinned-adapter-bundles)) | a pinned bundle is missing or edited, or an adapter does not start (`unpinned` / `source-changed` are a `warn`) |
| `repo_config` | `main`'s `sace.toml` and the repo's `local.toml` are valid and no path in them is stale ([repo facts](./REPO_CONFIG.md)); no `sace.toml` is `ok` | either file is invalid or names a missing path (a missing `requires_local` value or `sandbox.reuse` directory, or an `[[adapters]]` language with no registered adapter, is a `warn`) |
| `path_headroom` | the worst-case projected path (`run_tests` test-slot workspace prefix + the repo's longest path) stays under Windows' 260-char `MAX_PATH`; always `ok` off Windows or with `LongPathsEnabled=1` | on Windows it leaves fewer than 16 chars (fewer than 40 is a `warn`): set `SACE_SCRATCH_ROOT` (or `serve --scratch-root`) to a short directory such as `C:\.sace\t`, or enable `LongPathsEnabled` |
| `run_tests` | `--test-command` (default `git --version`; add args with `--test-arg`) passes in the `run_tests` sandbox on `--target-ref` | it fails or times out (skipped for a read token or with `--no-run-tests`) |

`repo_root`, `adapters`, `repo_config` and `path_headroom` read `--data-dir` (run the doctor on the server host); without it they are skipped. Each network or subprocess step is bounded by `--timeout-ms` (default 30000), except the `run_tests` reply, which waits up to `--run-tests-timeout-ms` (default 300000): the first run after a server restart builds the sandbox before the command starts, which can take minutes on a large repo. The doctor never writes anything: it calls only `head`, `branch` list, and the one `test` command over direct `POST /v1/repos/{repo}/sgp`.

**Scratch root (Windows `MAX_PATH`, #282):** `run_tests` projects every repo file under `<scratch root>/sace-t/<8 hex>-p<pid>/w-<8 hex>-p<pid>-s<slot>/`. The scratch root is `serve --scratch-root <abs dir>`, else `$SACE_SCRATCH_ROOT` (or `$SACE_SCRATCH_DIR`), else on Windows the short `<drive>:\.sace\t` when it can be created, else the system temp dir. A path past `MAX_PATH` fails with a hint naming these settings; the scratch sweep reaps both this layout and the pre-#282 `sace-test-target/` and `workspace-*-slot-*` dirs.

**Exit code:** `0` when no check is `FAIL` (`warn` and `skip` pass), `1` otherwise, including bad arguments.

**`--json`** prints `{ "ok": bool, "repo": "<id>", "checks": [{ "name", "status": "ok"|"warn"|"fail"|"skip", "detail", "hint"? }] }` in the order above. For agent instructions: *"Run `sace-server doctor --runtime --json ...` first; if it exits non-zero, report the `fail` checks with their `hint` and stop."*

`sace up` and the setup-time `sace doctor` (#151) do not write a `sace.toml` draft: write one by hand ([repo facts](./REPO_CONFIG.md)) and validate it with `sace-server repo config check <file>`.

## Run parallel agents in one workspace

Add the [SACE agent template](./SACE_AGENT_TEMPLATE.md) to your project's `AGENTS.md` or `CLAUDE.md` and point each agent at `sgp` with a distinct `SACE_AGENT` and `SACE_SGP_SESSION`.

Give each agent a distinct set of symbols directly on `main`. Each agent opens its own sticky transaction on first write, stages and runs impacted tests, rebases when needed, and commits small compiling slices straight to `main`. Dependent agents read the latest `main` after a commit lands. By default, `[policy.branches]` rejects routine `create_branch` calls from `Role::Commit` tokens (`policy.main_first`) so agents stay on `main` and cut PRs with `sgp pr` (see [MAIN_FIRST_WORKFLOW.md](./MAIN_FIRST_WORKFLOW.md)).

To opt a repository into SACE's 3-stage **Blind Red-Team → Hot-Context SACE Fixer → Fresh Round 2 Verifier** pipeline ([`REVIEW.md`](../REVIEW.md) §2), run `sace connect --red-team` (adds the opt-in Red-Team rule block to repo agent instruction files and installs the `/sace-red-team` skill) and generate stage prompts with `sace agent template reviewer`, `sace agent template fixer`, and `sace agent template verifier`.

## Optional `sgp hook-guard` for Claude Code

This step is optional. `sgp hook-guard` is a cross-platform (Windows, Linux, macOS) Claude Code `PreToolUse` hook that steers agents to `sgp` directly on `main` inside SACE-managed repositories. It runs as a short-lived process (no resident memory), reads only local files (no network, daemon or subprocess calls), and finishes in about a millisecond. Add it to `.claude/settings.json` (project) or `~/.claude/settings.json` (user) — see [MAIN_FIRST_WORKFLOW.md](./MAIN_FIRST_WORKFLOW.md#cross-platform-sgp-hook-guard-windows-linux-macos) for Windows PowerShell/`cmd.exe`, macOS, and Linux configuration examples:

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

For a locally registered repository, the guard reads `$SACE_HOME/data/registry.json` (default `~/.sace/data/registry.json`) to identify the checkout root and inspects `sace.toml` for `[policy.branches]`. Shell and path parsing works identically across Linux (`sh`/`bash`/`zsh`), macOS (`zsh`/`bash`), and Windows (PowerShell `pwsh.exe`/`powershell.exe`, `cmd.exe /c`, Git Bash, `.exe`/`.cmd`/`.bat`/`.ps1` normalization, `Set-Location`/`sl`, `&` call operator, and drive/backslash paths). Inside the registered repository:

| Tool call | Decision |
| --- | --- |
| `Edit`, `Write`, `MultiEdit`, `NotebookEdit` on a tracked path | Deny: use `sgp edit` / `sgp write-file` |
| `Read`, `Grep`, `Glob` on tracked source | Deny: use `sgp read` / `sgp grep` / `sgp list`. Allowed with `--mutations-only` or `SACE_GUARD_READS=0` |
| `Bash`: `rg`, `grep -r`, `sed -i`, `tee` or `>` redirects on tracked files | Searches follow the `Read` rule; writes follow the `Edit` rule |
| `Bash`: `git worktree` | Deny: work directly on SACE `main` through `sgp` and cut PRs with `sgp pr` |
| `Bash`: routine `sgp branch create`, `sgp run` branch-create payloads, or mutating `sgp --ref <non-main>` | Deny by default; allowed when `[policy.branches] allow_agent_create = true` in `sace.toml` with a valid `--reason`, or when `SACE_ALLOW_BRANCH=1` is set |
| `Bash`: read-only `sgp --ref origin-main read ...`, `sgp diff` | Allow |
| `Bash`: `git commit`, `git rebase`, `git push`, `git merge --squash` | Deny only while an `sgp` session holds an open transaction for this repository: run `sgp commit`, then `sgp pr` / `sgp export-git` |
| Everything else, including `sgp`, `sace`, `cargo`, `npm`, `pytest` and read-only Git (`status`, `diff`, `log`) | Allow |

The hook never guards paths outside the repository root, `.git/`, `.sace/`, `target/`, `node_modules/`, log files, or files matched by the root `.gitignore` or `.sace/ignore`. Here-document bodies, such as code piped to `sgp edit`, are not parsed as commands. Set `SACE_ALLOW_BRANCH=1` to allow sanctioned branch commands or `SACE_BYPASS_GUARD=1` to turn the hook off for a session. A denial is Claude Code's `permissionDecision: "deny"` JSON with exit code 0. Pass `--exit-code` for harnesses that expect exit status 2 with the reason on stderr. An empty or malformed payload is allowed with a warning on stderr, so a hook problem never blocks a session.

## Upgrade a Running Server (`upgrade`)

One command replaces the binary of a running server, restarts it, smoke-tests it, and rolls back automatically when the new build does not come up healthy:

```bash
SACE_TOKEN=<admin-or-commit token> ~/.sace/bin/sace server upgrade \
  --from ./target/release/sace \
  --data-dir ~/.sace/data --url http://127.0.0.1:8442 --repo myrepo
```

`sace-server upgrade` takes the same options. Run it from the installed binary (or pass `--binary <installed path>`). The steps, in order:

1. **Preflight** (nothing changes yet): `<data-dir>/upgrade.lock` is taken, so two upgrades never interleave. `--from` runs and prints the same usage as the installed binary (`sace` or `sace-server`) and differs from it. The binary's directory and `<data-dir>/backups` are writable. The running server passes the doctor's `server` and `sgp` checks (`--force` skips this gate, for example when no server runs).
2. **Stop:** `serve` records itself in `<data-dir>/serve.json` (pid, binary path and SHA-256, argv, working directory, environment, stop file and supervisor; `0600`, since the argv and environment may hold tokens).
   - A server run by `sace service` is stopped and later started through `systemd`, `launchd` or Task Scheduler, which would otherwise respawn it or lose track of it.
   - A server under any other systemd unit or launchd job is refused unless you pass `--stop-command <program> [--stop-arg <arg>]...` together with `--restart-command` (for example `systemctl --user stop my.service` and `systemctl --user start my.service`). Other supervisors (a Windows service, NSSM, supervisord, pm2, a container restart policy) are not detected: always pass both commands for them.
   - Any other server drains and exits when its stop file appears: `$SACE_MANAGED_STOP` for the `sace up` daemon (the file `sace down` writes), `<data-dir>/serve.stop` otherwise. Servers older than this feature ignore it and are force-stopped after `--stop-timeout-ms` (default 20000): `taskkill /T /F` on Windows, `SIGTERM` then `SIGKILL` elsewhere.
3. **Backup:** every `*.sace.db` (with `-wal` / `-shm` / `-journal`), `registry.json`, `tokens.json`, `session.key` and promotion journals are copied to `<data-dir>/backups/upgrade-<UTC stamp>/` (`0700` on Unix). The server is stopped at this point, so the copy is consistent.
4. **Swap:** the installed binary is renamed to `<binary>.old-<stamp>` (Windows can rename a running executable but cannot overwrite it), and the new one is copied beside it and renamed into place.
5. **Restart:** through the service manager, `--restart-command <program> [--restart-arg <arg>]...`, or the recorded `serve` argv in the recorded working directory with the recorded environment (so `SACE_MANAGED_STOP`, `SACE_WORKER_TOKEN` and the rest carry over). Direct restarts append their output to `<data-dir>/serve-upgrade.log`. On Windows the server is started through WMI (`Win32_Process.Create`) with that environment, so it inherits no handles and does not belong to the shell or tool that ran `upgrade`; `cmd.exe` appends its output to the log, so an argument containing `"`, `%` or a line break is refused.
6. **Wait** (up to `--start-timeout-ms`, default 60000) until `serve.json` names a new pid running the new binary's SHA-256 and `/healthz` answers.
7. **Smoke test:** the doctor's `server`, `sgp`, `token`, `adapters` and `run_tests` checks directly against `POST /v1/repos/{repo}/sgp` ([Runtime Health Check](#runtime-health-check-doctor---runtime); `--test-command` / `--no-run-tests` apply). `git` and `repo_root` describe repo sync, not the binary, so they never trigger a rollback.

If step 4, 5, 6 or 7 fails, the new server is stopped (including one that hangs before writing `serve.json`), the new binary is moved aside as `<binary>.failed-<stamp>`, the old binary and the backed-up data files are restored, and the old server is restarted the same way. If the new server cannot be stopped, nothing is restored and the report says so. `rolled_back` is `true` only when the old server answers again. The exit code is `0` only when the new binary serves and passed the smoke test. `--json` prints `{ upgraded, rolled_back, steps: [{ step, status, detail }], backup_dir, previous_binary, smoke, stale_proxies }`.

`<binary>.old-<stamp>` and the backups are kept for a manual rollback; delete them once you are satisfied. A server started before this feature has no `serve.json`: for the first upgrade, pass `--pid <its pid>` and `--restart-command` (for example `powershell -NoProfile -File <start script>`). A rollback to it waits for `/healthz`.
