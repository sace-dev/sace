# SACE Server & Direct SGP Setup

`sace-server` serves one or more repositories over direct HTTP SGP (`POST /v1/sgp` and `POST /v1/repos/{repo}/sgp`), REST, SSE `/events`, `GET /v1/health/diagnostics`, and Prometheus `/metrics` from a single lightweight process (~12 MB idle RAM).

Working with teammates on GitHub? After setup, follow [GITHUB_WORKFLOW.md](./GITHUB_WORKFLOW.md) to pull merged PRs and export your own. For pipeline step schemas and grammar, see [SGP.md](./SGP.md).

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

> **Deprecated flag:** `--tool-profile` and `SACE_TOOL_PROFILE` are accepted as harmless no-ops (printing a deprecation notice to stderr) so existing service units continue to boot without immediate edits, and can be removed from unit files at any time.

## 3. Direct HTTP SGP Endpoint

SACE speaks SGP directly over HTTPS/HTTP with **zero MCP handshake, JSON-RPC envelope, or SSE session negotiation**:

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

`sgp` sends SGP verbs directly to `POST /v1/repos/{repo}/sgp` with zero MCP ceremony, streaming live progress heartbeats to stderr during long builds and tests:

```bash
export SACE_AGENT=agent-1
export SACE_SGP_SESSION=agent-1

sgp grep 'fn parse_config'                # also: search, list, callers, split
sgp read crates/app/src/config.rs::parse_config
sgp split crates/app/src/config.rs        # plan cohesive module split + visibility boundaries
sgp rename crates/app/src/config.rs::parse_config parse_app_config [--metadata-only]
sgp edit crates/app/src/config.rs::parse_config <<'EOF'
pub fn parse_config(text: &str) -> Result<Config, Error> {
    toml::from_str(text).map_err(Error::from)
}
EOF
sgp test --impacted-only -- cargo test    # or: sgp test --suite unit --impacted-only
sgp diff
sgp commit -m "Parse config with toml"
sgp pr                                    # or: sgp export-git --out /tmp/out [--branch <b>] [--surgical]
```

- **Sticky transaction:** the first write opens a transaction on `main`, and subsequent `edit`, `write-file`, `rename`, `move`, `test`, `diff`, and `commit` commands in the same session attach to it automatically. Set distinct `SACE_AGENT` and `SACE_SGP_SESSION` values per parallel agent.
- **Pipelines:** pipe multi-step JSON to `sgp run` on stdin (see [SGP.md](./SGP.md)).
- **Remote servers:** pass `--server <url>` with `--token`, `--token-file`, or `$SACE_TOKEN` (and `$SACE_CA_PEM` for a custom CA).

## 5. Runtime Health Check & Operations

Verify the server, direct SGP endpoint, token role, Git sync state, pinned adapters, and `run_tests` sandbox before starting an agent wave:

```bash
SACE_TOKEN=<token> ~/.sace/bin/sace-server doctor --runtime \
  --url http://127.0.0.1:8443 --repo myrepo \
  --data-dir ~/.sace/data --min-role commit
```

For dynamic HTTPS repository onboarding (`POST /v1/repos`), live adapter promotion (`POST /v1/repos/{repo}/adapters`), GitHub sync (`pull_from_git`), `sgp hook-guard`, and zero-downtime `sace-server upgrade`, see [MCP_SETUP.md](./MCP_SETUP.md) (retained for existing operational reference links) and [WRITING_AN_ADAPTER.md](./WRITING_AN_ADAPTER.md).
