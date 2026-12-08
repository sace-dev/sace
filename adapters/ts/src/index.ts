import * as fs from "node:fs";
import * as readline from "node:readline";
import { fileURLToPath } from "node:url";
import { renameSymbolBody } from "./rename.js";
import { analyzeSymbol, impactedBy, importFiles, importRepo, parseSymbol, projectContainer, shutdownAdapter, validateScoped, validateScopedTsgo } from "./ts_engine.js";
import type { AdapterRequest, AdapterResponse, Contract, Snapshot } from "./protocol.js";

const DEFAULT_ENGINE = (process.env["SACE_TS_ENGINE"] ?? "tsgo").toLowerCase();

/**
 * Adapter #1: TypeScript LanguageAdapter sidecar (SACE v3 §3.3).
 *
 * Uses the native Go TypeScript 7 compiler (`tsgo`) by default for fast scoped type-checking,
 * with `SACE_TS_ENGINE=tsc` available for differential cross-checking against TS 5.8.
 */
export function handleRequest(req: AdapterRequest): AdapterResponse {
  try {
    switch (req.method) {
      case "import_repo": {
        const repoRoot = String(req.params["repo_root"] ?? "");
        const files = req.params["files"];
        const snapshot = importRepo(repoRoot, Array.isArray(files) ? files.map(String) : undefined);
        return { id: req.id, ok: true, result: snapshot };
      }
      case "import_files": {
        const repoRoot = String(req.params["repo_root"] ?? "");
        const files = ((req.params["files"] as string[]) ?? []).map(String);
        const workspace = req.params["workspace_files"];
        return { id: req.id, ok: true, result: importFiles(repoRoot, files, Array.isArray(workspace) ? workspace.map(String) : undefined) };
      }
      case "project_container": {
        const snapshot = req.params["snapshot"] as Snapshot;
        const containerId = String(req.params["container_id"] ?? "");
        const projected = projectContainer(snapshot, containerId);
        return { id: req.id, ok: true, result: projected };
      }
      case "validate_scoped": {
        const snapshot = req.params["snapshot"] as Snapshot;
        const toCheck = (req.params["to_check"] as string[]) ?? [];
        const engine = String(req.params["engine"] ?? DEFAULT_ENGINE).toLowerCase();
        const diagnostics =
          engine === "tsc" ? validateScoped(snapshot, toCheck) : validateScopedTsgo(snapshot, toCheck);
        return { id: req.id, ok: true, result: { diagnostics, engine } };
      }
      case "impacted": {
        const snapshot = req.params["snapshot"] as Snapshot;
        const target = String(req.params["target"] ?? "");
        return { id: req.id, ok: true, result: { impacted: impactedBy(snapshot, target) } };
      }
      case "compute_derived_writes": {
        // Exported symbols enforce explicit types; non-exported inference fixpoint wired next.
        return { id: req.id, ok: true, result: { derived_writes: {} } };
      }
      case "classify_compat": {
        const oldC = req.params["old"] as Contract;
        const newC = req.params["new"] as Contract;
        const cls = oldC.contract_hash === newC.contract_hash ? "Identical" : "Breaking";
        return { id: req.id, ok: true, result: { compat: cls } };
      }
      case "analyze_symbol":
      case "resolve_and_extract": {
        // Re-extract `refs` + `contract` of one (edited) symbol against the overlay snapshot.
        const snapshot = req.params["snapshot"] as Snapshot;
        const symbolId = String(req.params["symbol_id"] ?? "");
        return { id: req.id, ok: true, result: analyzeSymbol(snapshot, symbolId) };
      }
      case "extract_contract": {
        const snapshot = req.params["snapshot"] as Snapshot;
        const symbolId = String(req.params["symbol_id"] ?? "");
        return { id: req.id, ok: true, result: { contract: analyzeSymbol(snapshot, symbolId).contract } };
      }
      case "parse_symbol": {
        const body = String(req.params["body"] ?? "");
        return { id: req.id, ok: true, result: parseSymbol(body) };
      }
      case "rename_symbol_body": {
        // AST-aware identifier rename inside one body / import line: `{ body, replacements }`.
        const result = renameSymbolBody(
          String(req.params["body"] ?? ""),
          String(req.params["old_name"] ?? ""),
          String(req.params["new_name"] ?? ""),
          Boolean(req.params["is_definition"]),
        );
        return { id: req.id, ok: true, result };
      }
      default:
        return { id: req.id, ok: false, error: `unknown method: ${String(req.method)}` };
    }
  } catch (err) {
    return {
      id: req.id,
      ok: false,
      error: err instanceof Error ? err.stack ?? err.message : String(err),
    };
  }
}

function isMainModule(): boolean {
  const argv1 = process.argv[1];
  if (!argv1) return false;
  try {
    return fs.realpathSync(fileURLToPath(import.meta.url)) === fs.realpathSync(argv1);
  } catch {
    return import.meta.url === `file://${argv1}`;
  }
}

if (isMainModule()) {
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  rl.on("line", (line) => {
    const trimmed = line.trim();
    if (!trimmed) return;
    try {
      const req = JSON.parse(trimmed) as AdapterRequest;
      const res = handleRequest(req);
      process.stdout.write(`${JSON.stringify(res)}\n`);
    } catch (err) {
      const res: AdapterResponse = {
        id: 0,
        ok: false,
        error: err instanceof Error ? err.message : String(err),
      };
      process.stdout.write(`${JSON.stringify(res)}\n`);
    }
  });
  // The SACE client closes stdin first (EOF) and only SIGKILLs after a grace period: clean up the
  // `sace-tsgo-*` overlay dir right away, then let pending stdout drain and the process exit. The
  // unref'd timer only fires if something (e.g. a stuck child) would keep the event loop alive.
  rl.on("close", () => {
    shutdownAdapter();
    setTimeout(() => process.exit(0), 2000).unref();
  });
}

