//! JSON-RPC 2.0 envelope handling and MCP `tools/list` schema assembly.

use crate::{
    REF_PARAM_DESC, SgpServer, ToolRequest, bloat_audit, dep_index, deps, read_neighborhood,
    read_symbols, split_suggest, write_file,
};
use sace_engine::{LanguageAdapter, ObjectStore};
use serde_json::{Value, json};

const COMMITS_PARAM_DESC: &str =
    "Each a SACE commit id, ref (e.g. origin-main) or recorded Git SHA";

/// Shared `resolutions` parameter description of `merge_branches` / `preview_merge`.
const RESOLUTIONS_PARAM_DESC: &str = "symbol_id -> body string or {\"delete\":true}; container_id -> {\"external_imports\",\"dep_order\"}; validated and policy-checked, fails closed on unused or invalid keys";

impl SgpServer {
    /// Standard MCP JSON-RPC 2.0 protocol envelope handler (`initialize`, `tools/list`, `tools/call`).
    pub fn handle_jsonrpc(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        session_id: &str,
        msg: &Value,
    ) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(json!({}));

        // JSON-RPC notifications (no `id`) get no reply.
        let id = id?;

        let result = match method {
            "initialize" => {
                // The client's name becomes this session's default commit author.
                if let Some(name) = params
                    .get("clientInfo")
                    .and_then(|c| c.get("name"))
                    .and_then(Value::as_str)
                    .filter(|n| !n.trim().is_empty())
                {
                    if !self.client_agents.contains_key(session_id)
                        && self.client_agents.len() >= self.max_sessions
                        && let Some(oldest) = self.client_agents.keys().next().cloned()
                    {
                        self.client_agents.remove(&oldest);
                    }
                    self.client_agents
                        .insert(session_id.to_string(), name.to_string());
                }
                json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "sace-sgp", "version": "0.1.0" }
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": Self::tool_schemas() }),
            "tools/call" => {
                let tool = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let resp = self.handle(
                    store,
                    adapter,
                    &ToolRequest {
                        session_id: session_id.to_string(),
                        tool,
                        params: args,
                    },
                );
                let text = serde_json::to_string(&resp).unwrap_or_default();
                json!({
                    "isError": !resp.ok,
                    "content": [{ "type": "text", "text": text }]
                })
            }
            other => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("method not found: {other}") }
                }));
            }
        };

        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    /// MCP tool schema list for `tools/list`.
    /// `pull_from_git` (#55): one-step fetch + tracking-ref sync + symbol merge.
    fn pull_from_git_tool_schema() -> Value {
        json!({ "name": "pull_from_git", "description": "git fetch <remote>, sync <remote>/<remote_branch> onto tracking_ref, then symbol-merge it into target_ref (CAS-retried). Same-symbol conflict: merged:false + conflicts (tracking_ref updated, target_ref untouched)", "inputSchema": { "type": "object", "required": ["repo"], "properties": { "repo": { "type": "string" }, "remote": { "type": "string", "description": "Default origin" }, "remote_branch": { "type": "string", "description": "Default main" }, "tracking_ref": { "type": "string", "description": "Default origin-main" }, "target_ref": { "type": "string", "description": "Default main" }, "from": { "type": "string", "description": "Git baseline (default: tracking_ref's cursor)" }, "fetch": { "type": "boolean", "description": "Default true" }, "max_cas_retries": { "type": "integer", "description": "CAS retries on target_ref (default 8)" } } } })
    }

    pub fn tool_schemas() -> Value {
        let mut tools = json!([
            { "name": "head", "description": "commit_id + snapshot_id of a ref or commit id", "inputSchema": { "type": "object", "properties": { "ref": { "type": "string", "description": REF_PARAM_DESC } } } },
            { "name": "list_containers", "description": "List containers (files / modules). compact=true: \"path (container_id, N)\" strings; paths_only=true: paths only", "inputSchema": { "type": "object", "properties": { "prefix": { "type": "string" }, "compact": { "type": "boolean" }, "paths_only": { "type": "boolean" }, "limit": { "type": "integer" }, "inventory": { "type": "boolean" }, "ref": { "type": "string", "description": REF_PARAM_DESC } } } },
            { "name": "search_symbols", "description": "Start in the graph: search by substring, semantic BM25, or hybrid. Batch queries deduplicate by symbol id in query order", "inputSchema": { "type": "object", "oneOf": [{ "required": ["query"] }, { "required": ["queries"] }], "properties": { "query": { "type": "string" }, "queries": { "type": "array", "minItems": 1, "items": { "type": "string" } }, "mode": { "type": "string", "enum": ["exact", "semantic", "hybrid"] }, "limit": { "type": "integer", "description": "Total unique hits; default 200 exact, 20 semantic / hybrid" }, "count_results": { "type": "boolean" }, "path_prefix": { "type": "string" }, "kind": { "type": "string" }, "ref": { "type": "string", "description": REF_PARAM_DESC } } } },
            { "name": "grep_graph", "description": "Substring search over symbol bodies. Batch patterns return hit groups + shared symbol metadata", "inputSchema": { "type": "object", "oneOf": [{ "required": ["pattern"] }, { "required": ["patterns"] }], "properties": { "pattern": { "type": "string" }, "patterns": { "type": "array", "minItems": 1, "items": { "type": "string" } }, "path_prefix": { "type": "string" }, "limit": { "type": "integer", "description": "Total hits; default 100 for a single pattern" }, "count_results": { "type": "boolean" }, "max_matches_per_pattern": { "type": "integer", "description": "Batch hits per pattern; default 100" }, "ref": { "type": "string", "description": REF_PARAM_DESC } } } },
            { "name": "read_symbol", "description": "Read one symbol: body, contract, path, source_line. Opt-in: include_outline (siblings), include_deps (1-hop dependency_contracts), include_imports, include_metadata (hashes, refs). read_symbols batches", "inputSchema": { "type": "object", "required": ["symbol_id"], "properties": { "tx_id": { "type": "integer", "description": "Read YOUR open tx (base + staged); exclusive with ref. Adds staged / container_staged" }, "symbol_id": { "type": "string" }, "include_outline": { "type": "boolean" }, "include_deps": { "type": "boolean" }, "include_imports": { "type": "boolean" }, "include_metadata": { "type": "boolean" }, "ref": { "type": "string", "description": REF_PARAM_DESC } } } },
            { "name": "read_container", "description": "Container outlines or projected source (bodies=true). Batch paths / container_ids return containers in target order", "inputSchema": { "type": "object", "properties": { "tx_id": { "type": "integer", "description": "Read YOUR open tx; exclusive with ref" }, "container_id": { "type": "string" }, "path": { "type": "string" }, "container_ids": { "type": "array", "minItems": 1, "items": { "type": "string" } }, "paths": { "type": "array", "minItems": 1, "items": { "type": "string" } }, "bodies": { "type": "boolean" }, "ref": { "type": "string", "description": REF_PARAM_DESC } } } },
            { "name": "callers", "description": "Live dependents over resolved edges: path, source_line, edge_kinds, hop, via, call_path, call_site. coverage.status: static_complete | partial_dynamic | incomplete (unresolved edge to target) | unknown", "inputSchema": { "type": "object", "required": ["symbol_id"], "properties": { "resolve_name": { "type": "boolean" }, "tx_id": { "type": "integer", "description": "Callers at YOUR open tx (base + staged); exclusive with ref" }, "symbol_id": { "type": "string" }, "depth": { "type": "integer", "description": "Transitive hops (default 1, max 5)" }, "ref": { "type": "string", "description": REF_PARAM_DESC } } } },
            { "name": "begin_tx", "description": "Start an MVCC tx on the shared SACE ref; coordinate by role and skip Git worktrees. Author: agent_id > server --agent-id / SACE_AGENT_ID > MCP clientInfo.name > session", "inputSchema": { "type": "object", "properties": { "ref": { "type": "string" }, "base_commit": { "type": "string", "description": "Optional ancestor commit to stage against" }, "agent_id": { "type": "string", "description": "Commit author for this tx" }, "intent": { "type": "string" } } } },
            { "name": "write_symbol", "description": "Stage a new body for one symbol; refs + contract re-extracted (contract_surface overrides). Returns advisory diagnostics", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id", "body"], "properties": { "include_refs": { "type": "boolean", "description": "Include raw refs (default false)" }, "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" }, "body": { "type": "string" }, "contract_surface": { "type": "string" } } } },
            { "name": "replace_in_symbol", "description": "Exact, unique string replacement in one symbol's body; refs + contract re-extracted", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id", "old", "new"], "properties": { "include_refs": { "type": "boolean", "description": "Include raw refs (default false)" }, "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" }, "old": { "type": "string" }, "new": { "type": "string" } } } },
            { "name": "rename_symbol", "description": "All-or-nothing rename in tx_id. update_references (default true) also rewrites it in its body, live caller bodies and their imports (not comments / strings); false = metadata only", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id", "new_name"], "properties": { "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" }, "new_name": { "type": "string" }, "update_references": { "type": "boolean" } } } },
            { "name": "move_symbol", "description": "Move a symbol to another container (body_hash unchanged)", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id", "container_id"], "properties": { "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" }, "container_id": { "type": "string" } } } },
            { "name": "delete_symbol", "description": "Stage a symbol tombstone", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id"], "properties": { "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" } } } },
            { "name": "rebase_tx", "description": "Move an open tx's base to HEAD, keeping staged writes", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" } } } },
            { "name": "commit", "description": "Validate and commit small compiling slices. On rejection, the tx keeps its staged writes (tx_alive, tx_id). Fix or rebase_tx, then retry.", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" }, "message": { "type": "string", "description": "Brief 1-sentence summary of changes" } } } },
            { "name": "abort", "description": "Discard a tx and release its GC pin", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" } } } },
            { "name": "merge_branches", "description": "N-way causal merge of commits onto target_ref (default main; HEAD always a parent). Any unresolvable entry errors, target_ref unchanged", "inputSchema": { "type": "object", "required": ["commits"], "properties": { "commits": { "type": "array", "items": { "type": "string" }, "description": COMMITS_PARAM_DESC }, "target_ref": { "type": "string", "description": "Ref to advance (default main)" }, "resolutions": { "type": "object", "additionalProperties": { "type": ["string", "object"] }, "description": RESOLUTIONS_PARAM_DESC } } } },
            { "name": "preview_merge", "description": "Dry-run merge of exactly these commits; no ref changes (returns resolved commit ids)", "inputSchema": { "type": "object", "required": ["commits"], "properties": { "commits": { "type": "array", "items": { "type": "string" }, "description": COMMITS_PARAM_DESC }, "resolutions": { "type": "object", "additionalProperties": { "type": ["string", "object"] }, "description": RESOLUTIONS_PARAM_DESC } } } },
            { "name": "export_git", "description": "Project a ref / commit to out_dir. surgical=true fails closed if Git HEAD != base_ref or an existing file drifts on splice miss (zero files written); pass git_branch to export onto a new Git branch anchored to base_ref without mutating the working tree", "inputSchema": { "type": "object", "required": ["out_dir"], "properties": { "out_dir": { "type": "string" }, "ref": { "type": "string" }, "surgical": { "type": "boolean" }, "base_ref": { "type": "string", "description": "Ref / commit matching the files in base_dir" }, "base_dir": { "type": "string", "description": "Default out_dir" }, "git_branch": { "type": "string", "description": "Export onto this new Git branch anchored to base_ref (temp worktree, leaves base_dir untouched)" }, "base_git_sha": { "type": "string", "description": "Explicit Git base commit for git_branch (defaults to base_ref recorded Git SHA)" }, "message": { "type": "string", "description": "Commit message for git_branch export" } } } },
            { "name": "slice_pr", "description": "Split base_commit..target_commit into ordered, dependency-closed, validated stacked PR slices; optionally stored as refs or materialized as Git branches / dirs", "inputSchema": { "type": "object", "required": ["base_commit", "target_commit"], "properties": { "base_commit": { "type": "string" }, "target_commit": { "type": "string" }, "groups": { "type": "array", "items": { "type": "array", "items": { "type": "string" } }, "description": "Ordered groups of symbol ids / names, container ids or paths (default: auto clustering)" }, "store_refs": { "type": "string", "description": "Store slices as <prefix>/<n>" }, "materialize": { "type": "object", "properties": { "mode": { "type": "string", "enum": ["git", "dir"] }, "repo": { "type": "string" }, "base_rev": { "type": "string" }, "branch_prefix": { "type": "string" }, "message": { "type": "string" }, "base_dir": { "type": "string" }, "out_root": { "type": "string" } } } } } },
            { "name": "sync_from_git", "description": "Import only git-changed files (from..to, or from..working tree) as a commit on target_ref. Refused if target_ref has SACE commits past `from` (sync a tracking ref and merge, or pull_from_git)", "inputSchema": { "type": "object", "required": ["repo"], "properties": { "repo": { "type": "string" }, "from": { "type": "string", "description": "Git baseline (default: target_ref's recorded cursor)" }, "to": { "type": "string", "description": "Git revision (omit = working tree)" }, "target_ref": { "type": "string" }, "parent_ref": { "type": "string", "description": "Fork target_ref from this if missing" }, "allow_clobber": { "type": "boolean", "description": "Overwrite local same-file edits (default false)" } } } },
            { "name": "gc_sweep", "description": "Offline mark-and-sweep GC of unreachable snapshots and blobs", "inputSchema": { "type": "object", "properties": {} } },
            { "name": "create_container", "description": "Stage a new container (file / module) at a safe relative path; a concurrent same path / id create fails (ContainerConflict)", "inputSchema": { "type": "object", "required": ["tx_id", "path"], "properties": { "tx_id": { "type": "integer" }, "path": { "type": "string", "description": "Relative; no absolute path, `..` or NUL" }, "language": { "type": "string", "description": "Default: the adapter's language" }, "kind": { "type": "string", "description": "Default module" }, "ordering_sensitive": { "type": "boolean" }, "external_imports": { "type": "array", "items": { "type": "string" }, "description": "Verbatim header lines, projected first" }, "container_id": { "type": "string", "description": "Default ctr_<path slug>" } } } },
            { "name": "delete_container", "description": "Stage a container (file) deletion. ContainerNotEmpty while live symbols remain unless cascade_symbols=true (tombstones them, advisory caller diagnostics)", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" }, "container_id": { "type": "string" }, "path": { "type": "string", "description": "Alternative to container_id" }, "cascade_symbols": { "type": "boolean" } } } },
            { "name": "update_container_imports", "description": "Edit a container's import / header lines. Prefer add / remove (remove first); external_imports replaces all ([] on a non-empty list needs confirm_clear=true). Revalidates live members", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" }, "container_id": { "type": "string" }, "path": { "type": "string", "description": "Alternative to container_id" }, "add": { "type": "array", "items": { "type": "string" }, "description": "Kept if already present" }, "remove": { "type": "array", "items": { "type": "string" } }, "external_imports": { "type": "array", "items": { "type": "string" } }, "confirm_clear": { "type": "boolean" } } } },
            { "name": "create_symbol", "description": "Stage a new declaration in a live container; kind / namespace / display_name / visibility default from the adapter. Same-scope create: ScopeCollision. Appended unless before_symbol_id or after_symbol_id (one) names a live sibling, else InvalidPlacement", "inputSchema": { "type": "object", "required": ["tx_id", "body"], "properties": { "include_refs": { "type": "boolean", "description": "Include raw refs (default false)" }, "tx_id": { "type": "integer" }, "container_id": { "type": "string" }, "path": { "type": "string", "description": "Alternative to container_id" }, "body": { "type": "string" }, "display_name": { "type": "string" }, "kind": { "type": "string" }, "namespace": { "type": "string" }, "visibility": { "type": "string" }, "symbol_id": { "type": "string" }, "contract_surface": { "type": "string" }, "before_symbol_id": { "type": "string" }, "after_symbol_id": { "type": "string" } } } },
            { "name": "run_tests", "description": "Run commands without a shell in one scratch projection. Scrubs credentials. Per-command defaults: 60000 ms, 65536 bytes.", "inputSchema": { "type": "object", "properties": { "command": { "type": "string" }, "commands": { "type": "array", "minItems": 1, "maxItems": 16, "items": { "type": "array", "minItems": 1, "items": { "type": "string" } }, "description": "Ordered [program, ...args]. Exclusive with command, args, suite." }, "fail_fast": { "type": "boolean", "default": true }, "suite": { "type": "string", "description": "sace.toml suite" }, "args": { "type": "array", "items": { "type": "string" } }, "tx_id": { "type": "integer" }, "ref": { "type": "string", "description": "Ref or commit (default main)." }, "projection": { "type": "string", "enum": ["auto", "full", "delta"] }, "timeout_ms": { "type": "integer" }, "max_output_bytes": { "type": "integer" }, "impacted_only": { "type": "boolean", "description": "Filter supported commands to impacted tests with tx_id. See impact_note." } } } }
        ]);
        // Commit-history tools: a second literal (one `json!` this size hits the macro
        // recursion limit).
        let history = json!([
            { "name": "log_commits", "description": "History newest first from ref (default main) across merge parents: commit_id, parents, seq, agent_id, message, timestamp_ms, snapshot_id", "inputSchema": { "type": "object", "properties": { "ref": { "type": "string", "description": REF_PARAM_DESC }, "limit": { "type": "integer", "description": "Default 20" } } } },
            { "name": "commit_info", "description": "Commit metadata + diff vs first parent: symbols and containers added / modified / deleted (container modified = metadata, imports or membership)", "inputSchema": { "type": "object", "properties": { "commit_id": { "type": "string", "description": "Commit id, ref or Git SHA (default: ref, else main)" }, "ref": { "type": "string" }, "limit": { "type": "integer", "description": "Max ids per diff list (default 200)" } } } }
        ]);
        if let (Value::Array(all), Value::Array(more)) = (&mut tools, history) {
            all.extend(more);
        }
        if let (Value::Array(all), Value::Array(more)) = (&mut tools, Self::move_tool_schemas()) {
            all.extend(more);
            all.push(Self::impact_tool_schema());
            all.push(Self::diff_refs_tool_schema());
            all.push(Self::diff_tx_tool_schema());
            all.push(Self::preview_tx_tool_schema());
            all.push(deps::install_packages_tool_schema());
        }
        // Prototype branch tools (`branches.rs`).
        if let (Value::Array(all), Value::Array(more)) = (&mut tools, Self::branch_tool_schemas()) {
            all.extend(more);
        }
        dep_index::extend_tool_schemas(&mut tools);
        // All-or-nothing multi-op staging (`stage_batch.rs`, issue #40) & batch read (#71).
        if let Value::Array(all) = &mut tools {
            all.push(read_symbols::read_symbols_tool_schema());
            all.push(read_neighborhood::read_neighborhood_tool_schema());
            all.push(split_suggest::suggest_split_tool_schema());
            all.push(Self::stage_batch_tool_schema());
            all.push(write_file::write_file_tool_schema());
            all.push(json!({
                "name": "run_codegen",
                "description": "Run a configured generator and stage its outputs.",
                "inputSchema": {
                    "type": "object",
                    "required": ["tx_id", "name"],
                    "properties": {
                        "tx_id": { "type": "integer" },
                        "name": { "type": "string" }
                    }
                }
            }));
            all.push(Self::pull_from_git_tool_schema());
            all.push(json!({
                "name": "export_pr",
                "description": "Export a PR or stack",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "ref": { "type": "string" },
                        "commits": { "type": "array", "items": { "type": "string" } },
                        "agent": { "type": "string" },
                        "stack": { "type": "boolean" },
                        "groups": { "type": "array", "items": { "type": "array", "items": { "type": "string" } } },
                        "branch_prefix": { "type": "string" },
                        "title": { "type": "string" },
                        "draft": { "type": "boolean" },
                        "dry_run": { "type": "boolean" },
                        "push": { "type": "boolean" },
                        "open_pr": { "type": "boolean" },
                        "affected_tests_file": {
                            "type": "string",
                            "description": "Repo-relative JSON output"
                        },
                        "include_affected_tests_in_body": {
                            "type": "boolean",
                            "description": "PR body section (default: auto)"
                        }
                    }
                }
            }));
        }
        // Graph completeness audit + `run_tests(record_runtime_edges)` (`graph_audit.rs`, #39).
        Self::extend_graph_audit_schemas(&mut tools);
        bloat_audit::extend_bloat_audit_schemas(&mut tools);
        // `max_bytes` on the budgeted read tools (`response_budget.rs`, #72).
        Self::extend_response_budget_schemas(&mut tools);
        tools
    }
}
