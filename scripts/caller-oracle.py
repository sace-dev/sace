#!/usr/bin/env python3
"""Differential TypeScript Compiler API caller oracle (Gate 6).

Samples `.ts` files from a live SACE server, resolves in-sample
property/method call sites `(caller_sym, callee_sym)` via the TypeScript
Compiler API in Node, queries `callers` on SACE, and enforces `--min-recall`.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import ssl
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid


ORACLE_HOST_JS = r"""
const fs = require("fs");
const path = require("path");
const { createRequire } = require("module");

function loadTs(candidates) {
  for (const cand of candidates) {
    if (!cand) continue;
    try {
      if (fs.existsSync(cand)) {
        const resolved = require.resolve(cand);
        return { ts: require(resolved), tsDir: toPosix(path.dirname(resolved)) };
      }
    } catch (_) {}
  }
  try {
    const resolved = createRequire(path.join(process.cwd(), "package.json")).resolve("typescript");
    return { ts: require(resolved), tsDir: toPosix(path.dirname(resolved)) };
  } catch (_) {}
  const resolved = require.resolve("typescript");
  return { ts: require(resolved), tsDir: toPosix(path.dirname(resolved)) };
}

function toPosix(p) { return p.split(path.sep).join("/"); }

function makeByteOffset(text) {
  if (Buffer.byteLength(text, "utf8") === text.length) return (pos) => pos;
  return (pos) => Buffer.byteLength(text.slice(0, pos), "utf8");
}

function symbolAtByte(entries, nonSynthetic, bytePos) {
  let bestId = null, bestSpan = Infinity;
  for (const e of entries) {
    if (!e || !e.symbol_id || !nonSynthetic[e.symbol_id]) continue;
    if (e.start_byte <= bytePos && bytePos < e.end_byte && (e.end_byte - e.start_byte) < bestSpan) {
      bestSpan = e.end_byte - e.start_byte;
      bestId = e.symbol_id;
    }
  }
  return bestId;
}

function buildProgramContext(payload) {
  const { ts, tsDir } = loadTs([
    payload.tsModule,
    payload.checkout && path.join(payload.checkout, "node_modules", "typescript"),
    payload.checkout && path.join(payload.checkout, "adapters", "ts", "node_modules", "typescript"),
    path.join(process.cwd(), "node_modules", "typescript"),
    path.join(process.cwd(), "adapters", "ts", "node_modules", "typescript"),
    payload.repoRoot && path.join(payload.repoRoot, "adapters", "ts", "node_modules", "typescript"),
  ]);
  const vRoot = toPosix(payload.checkout ? path.resolve(payload.checkout) : "/__sace_oracle__");
  const files = payload.files || {};
  const sampledAbs = new Map();
  const sampledDirs = new Set([vRoot]);
  for (const rel of Object.keys(files)) {
    const abs = toPosix(path.posix.join(vRoot, rel));
    sampledAbs.set(abs, rel);
    for (let d = path.posix.dirname(abs); d.length >= vRoot.length; d = path.posix.dirname(d)) {
      sampledDirs.add(d);
      if (d === vRoot || d === "/") break;
    }
  }
  const parsedCfg = ts.convertCompilerOptionsFromJson(payload.compilerOptions || {}, vRoot);
  const options = Object.assign({
    target: ts.ScriptTarget.ESNext, module: ts.ModuleKind.ESNext,
    moduleResolution: ts.ModuleResolutionKind.Bundler || ts.ModuleResolutionKind.NodeJs,
    jsx: ts.JsxEmit.ReactJSX, allowJs: true, skipLibCheck: true, noEmit: true,
  }, parsedCfg.options || {});
  const host = ts.createCompilerHost(options, true);
  const origExists = host.fileExists.bind(host), origRead = host.readFile.bind(host), origSf = host.getSourceFile.bind(host);
  const origDirExists = host.directoryExists ? host.directoryExists.bind(host) : null;
  const origRealpath = host.realpath ? host.realpath.bind(host) : null;
  const sfCache = new Map();
  const toRel = (fn) => {
    const norm = toPosix(path.resolve(fn));
    if (sampledAbs.has(norm)) return sampledAbs.get(norm);
    const vNorm = vRoot.replace(/\/+$/, "") + "/";
    if (norm.startsWith(vNorm)) {
      const rel = norm.slice(vNorm.length);
      if (Object.prototype.hasOwnProperty.call(files, rel)) return rel;
    }
    return null;
  };
  host.getCurrentDirectory = () => vRoot;
  host.directoryExists = (d) => sampledDirs.has(toPosix(path.resolve(d))) || (origDirExists ? origDirExists(d) : false);
  host.realpath = (p) => (toRel(p) !== null || sampledDirs.has(toPosix(path.resolve(p)))) ? toPosix(path.resolve(p)) : (origRealpath ? origRealpath(p) : p);
  host.fileExists = (fn) => toRel(fn) !== null || origExists(fn);
  host.readFile = (fn) => { const r = toRel(fn); return r !== null ? files[r] : origRead(fn); };
  host.getDefaultLibLocation = () => tsDir;
  host.getSourceFile = (fn, lv, onErr, sc) => {
    const r = toRel(fn);
    if (r !== null) {
      if (!sfCache.has(r)) sfCache.set(r, ts.createSourceFile(fn, files[r], lv, true));
      return sfCache.get(r);
    }
    return origSf(fn, lv, onErr, sc);
  };
  return { ts, sampledAbs, toRel, program: ts.createProgram(Array.from(sampledAbs.keys()), options, host) };
}
"""

ORACLE_WALK_JS = r"""
function main() {
  const payload = JSON.parse(fs.readFileSync(process.argv[process.argv.length - 1], "utf8"));
  const { ts, sampledAbs, toRel, program } = buildProgramContext(payload);
  const checker = program.getTypeChecker();
  const maps = payload.maps || {}, nonSynthetic = payload.nonSynthetic || {};
  const byteMappers = new Map();
  const getByteFn = (rel, text) => {
    if (!byteMappers.has(rel)) byteMappers.set(rel, makeByteOffset(text));
    return byteMappers.get(rel);
  };
  const edges = new Map();
  let callSitesScanned = 0;

  for (const abs of sampledAbs.keys()) {
    const sf = program.getSourceFile(abs), rel = sampledAbs.get(abs);
    if (!sf || !rel) continue;
    const callerEntries = maps[rel] || [], toCallerByte = getByteFn(rel, sf.text);
    function visit(node) {
      if (ts.isCallExpression(node) && ts.isPropertyAccessExpression(node.expression)) {
        callSitesScanned += 1;
        const callerSym = symbolAtByte(callerEntries, nonSynthetic, toCallerByte(node.getStart(sf)));
        if (callerSym) {
          let sym = checker.getSymbolAtLocation(node.expression.name) || checker.getSymbolAtLocation(node.expression);
          if (sym && (sym.flags & ts.SymbolFlags.Alias)) { try { sym = checker.getAliasedSymbol(sym); } catch (_) {} }
          for (const decl of ((sym && sym.getDeclarations && sym.getDeclarations()) || [])) {
            const dSf = decl.getSourceFile(), dRel = dSf && toRel(dSf.fileName);
            if (!dRel) continue;
            const calleeSym = symbolAtByte(maps[dRel] || [], nonSynthetic, getByteFn(dRel, dSf.text)(decl.getStart(dSf)));
            if (calleeSym) {
              const key = callerSym + "\0" + calleeSym;
              if (!edges.has(key)) {
                const lc = sf.getLineAndCharacterOfPosition(node.getStart(sf));
                edges.set(key, { caller_sym: callerSym, callee_sym: calleeSym, site: rel + ":" + (lc.line + 1), expr: node.expression.getText(sf).slice(0, 80) });
              }
            }
          }
        }
      }
      ts.forEachChild(node, visit);
    }
    visit(sf);
  }
  process.stdout.write(JSON.stringify({ files_compiled: sampledAbs.size, call_sites_scanned: callSitesScanned, edges: Array.from(edges.values()) }));
}
main();
"""

DEFAULT_DIR_RE = re.compile(r"(?:^|/)(?:orders|kiosk|acme)(?:/|$)", re.IGNORECASE)
TS_EXTS = (".ts", ".tsx", ".mts", ".cts")


def load_bearer_token(token_file: str | None) -> str:
    if token_file:
        text = Path(token_file).read_text(encoding="utf-8").strip()
        if not text:
            raise SystemExit(f"empty token file: {token_file}")
        return text
    env_tok = os.environ.get("SACE_TOKEN", "").strip()
    if env_tok:
        return env_tok
    fallback = Path.home() / ".sace" / "token"
    if fallback.is_file():
        return fallback.read_text(encoding="utf-8").strip()
    raise SystemExit("missing token: pass --token-file or set $SACE_TOKEN")


def sgp_endpoint(server: str, repo: str) -> str:
    parts = urllib.parse.urlsplit(server.strip())
    if parts.scheme not in {"http", "https"} or not parts.netloc:
        raise SystemExit(f"invalid --server URL: {server}")
    path = parts.path.rstrip("/")
    if not path.endswith("/sgp"):
        path = f"{path}/v1/repos/{repo}/sgp" if path in {"", "/"} else f"{path}/sgp"
    return urllib.parse.urlunsplit((parts.scheme, parts.netloc, path, "", ""))


def post_sgp(
    url: str,
    token: str,
    session: str,
    ssl_ctx: ssl.SSLContext | None,
    steps: list[dict],
    ref: str,
) -> dict:
    payload = {"tx": {"ref": ref}, "steps": steps}
    body = json.dumps(payload).encode("utf-8")
    headers = {
        "Authorization": f"Bearer {token}",
        "Content-Type": "application/json",
        "Accept": "application/json",
        "X-Sace-Session": session,
        "X-Sace-Client": "caller-oracle",
    }
    def run_sgp_cli() -> dict:
        parsed = urllib.parse.urlsplit(url)
        origin = f"{parsed.scheme}://{parsed.netloc}"
        parts = [p for p in parsed.path.split("/") if p]
        repo = urllib.parse.unquote(parts[2]) if len(parts) >= 4 and parts[0] == "v1" and parts[1] == "repos" else "command"
        env = dict(os.environ)
        env["SACE_TOKEN"] = token
        sgp_bin = env.get("SACE_SGP_BIN", "sgp")
        proc = subprocess.run(
            [sgp_bin, "--server", origin, "--repo", repo, "--no-tx", "--session", session, "run"],
            input=json.dumps(payload),
            text=True,
            capture_output=True,
            env=env,
            timeout=180,
        )
        raw = proc.stdout.strip()
        if not raw:
            raise RuntimeError(f"sgp run exited {proc.returncode}: {proc.stderr.strip()}")
        return json.loads(raw)
    transport = os.environ.get("SACE_ORACLE_TRANSPORT", "auto")
    for attempt in range(5):
        if transport == "sgp":
            reply = run_sgp_cli()
        else:
            req = urllib.request.Request(url, data=body, headers=headers, method="POST")
            try:
                with urllib.request.urlopen(req, timeout=180, context=ssl_ctx) as resp:
                    reply = json.loads(resp.read().decode("utf-8"))
            except urllib.error.HTTPError as err:
                raw = err.read().decode("utf-8", errors="replace")
                if err.code in {429, 503} and attempt < 4:
                    time.sleep(1.0 * (attempt + 1))
                    continue
                raise RuntimeError(f"SGP HTTP {err.code}: {raw}") from err
            except (ssl.SSLError, urllib.error.URLError) as err:
                reason = err.reason if isinstance(err, urllib.error.URLError) else err
                if transport == "auto" and isinstance(reason, ssl.SSLError):
                    os.environ["SACE_ORACLE_TRANSPORT"] = "sgp"
                    transport = "sgp"
                    reply = run_sgp_cli()
                else:
                    raise
        if reply.get("ok"):
            return reply["result"]
        if attempt < 4 and "retry_after_ms" in json.dumps(reply):
            time.sleep(1.0)
            continue
        raise RuntimeError(f"SGP step failed: {reply.get('error') or reply}")
    raise RuntimeError("SGP request exhausted retries")
def select_ts_paths(all_paths: list[str], prefixes: list[str], max_files: int) -> list[str]:
    ts_paths = [
        p
        for p in sorted(all_paths)
        if p.endswith(TS_EXTS) and not p.endswith(".d.ts") and "node_modules/" not in p
    ]
    if prefixes:
        norm = [pref.lstrip("./").rstrip("/") for pref in prefixes if pref.strip()]
        filtered = [p for p in ts_paths if any(p == pre or p.startswith(pre + "/") for pre in norm)]
    else:
        filtered = [p for p in ts_paths if DEFAULT_DIR_RE.search(p)]
    if len(filtered) <= max_files:
        return filtered
    return [filtered[(i * len(filtered)) // max_files] for i in range(max_files)]


def fetch_containers(
    url: str, token: str, session: str, ssl_ctx: ssl.SSLContext | None, ref: str, paths: list[str]
) -> tuple[dict[str, str], dict[str, list[dict]], dict[str, bool]]:
    files: dict[str, str] = {}
    maps: dict[str, list[dict]] = {}
    non_synthetic: dict[str, bool] = {}

    def ingest_one(path: str) -> None:
        res = post_sgp(
            url,
            token,
            session,
            ssl_ctx,
            [
                {"op": "read", "scope": "container", "path": path, "bodies": True},
                {"op": "read", "scope": "container", "path": path, "bodies": False},
            ],
            ref,
        )
        body_res = res["steps"][0]["result"]
        outline_res = res["steps"][1]["result"]
        for fpath, content in (body_res.get("files") or {}).items():
            files[fpath] = content
        for mpath, entries in (body_res.get("maps") or {}).items():
            maps[mpath] = entries
        for item in outline_res.get("outline") or []:
            sid = item.get("symbol_id")
            if sid and item.get("kind") not in {"import", "reexport", "trivia"}:
                non_synthetic[sid] = True

    for i in range(0, len(paths), 10):
        chunk = paths[i : i + 10]
        try:
            res = post_sgp(
                url,
                token,
                session,
                ssl_ctx,
                [
                    {"op": "read", "scope": "container", "paths": chunk, "bodies": True},
                    {"op": "read", "scope": "container", "paths": chunk, "bodies": False},
                ],
                ref,
            )
            body_ctrs = res["steps"][0]["result"].get("containers") or []
            out_ctrs = res["steps"][1]["result"].get("containers") or []
            if len(body_ctrs) != len(chunk) or len(out_ctrs) != len(chunk):
                raise RuntimeError("truncated batch")
            for bctr, octr in zip(body_ctrs, out_ctrs):
                files.update(bctr.get("files") or {})
                maps.update(bctr.get("maps") or {})
                for item in octr.get("outline") or []:
                    sid = item.get("symbol_id")
                    if sid and item.get("kind") not in {"import", "reexport", "trivia"}:
                        non_synthetic[sid] = True
        except RuntimeError:
            for p in chunk:
                ingest_one(p)
    return files, maps, non_synthetic


def load_tsconfig_options(
    url: str, token: str, session: str, ssl_ctx: ssl.SSLContext | None, ref: str, checkout: str | None
) -> dict:
    for name in ("tsconfig.json", "tsconfig.base.json"):
        if checkout and (Path(checkout) / name).is_file():
            try:
                raw = json.loads((Path(checkout) / name).read_text(encoding="utf-8"))
                if isinstance(raw.get("compilerOptions"), dict):
                    return raw["compilerOptions"]
            except (OSError, ValueError):
                pass
        try:
            res = post_sgp(url, token, session, ssl_ctx, [{"op": "read", "scope": "container", "path": name, "bodies": True}], ref)
            text = (res["steps"][0]["result"].get("files") or {}).get(name)
            if text:
                raw = json.loads(text)
                if isinstance(raw.get("compilerOptions"), dict):
                    return raw["compilerOptions"]
        except Exception:
            pass
    return {}


def run_ts_oracle(
    node_bin: str,
    files: dict[str, str],
    maps: dict[str, list[dict]],
    non_synthetic: dict[str, bool],
    compiler_options: dict,
    checkout: str | None,
    ts_module: str | None,
) -> dict:
    repo_root = str(Path(__file__).resolve().parents[1])
    payload = {
        "files": files,
        "maps": maps,
        "nonSynthetic": non_synthetic,
        "compilerOptions": compiler_options,
        "checkout": checkout,
        "tsModule": ts_module,
        "repoRoot": repo_root,
    }
    with tempfile.TemporaryDirectory(prefix="sace-caller-oracle-") as tmp:
        payload_path = Path(tmp) / "payload.json"
        payload_path.write_text(json.dumps(payload), encoding="utf-8")
        proc = subprocess.run(
            [node_bin, "-e", ORACLE_HOST_JS + "\n" + ORACLE_WALK_JS, str(payload_path)],
            capture_output=True,
            text=True,
            check=False,
        )
    if proc.returncode != 0:
        raise RuntimeError(f"node oracle helper failed ({proc.returncode}): {proc.stderr.strip()}")
    return json.loads(proc.stdout)


def evaluate_oracle(
    url: str,
    token: str,
    session: str,
    ssl_ctx: ssl.SSLContext | None,
    ref: str,
    gt_records: list[dict],
    sample_syms: dict[str, bool],
) -> dict:
    gt_edges = {(r["caller_sym"], r["callee_sym"]): r for r in gt_records}
    callees = sorted({r["callee_sym"] for r in gt_records})
    confirmed_edges: set[tuple[str, str]] = set()
    candidate_edges: set[tuple[str, str]] = set()
    saw_candidates = False

    for i in range(0, len(callees), 20):
        chunk = callees[i : i + 20]
        steps = [{"op": "callers", "symbol_id": sid} for sid in chunk]
        res = post_sgp(url, token, session, ssl_ctx, steps, ref)
        for sid, step in zip(chunk, res["steps"]):
            out = step["result"]
            for c in out.get("callers") or []:
                csid = c.get("symbol_id")
                if csid in sample_syms:
                    confirmed_edges.add((csid, sid))
            if "candidate_callers" in out:
                saw_candidates = True
                for c in out.get("candidate_callers") or []:
                    csid = c.get("symbol_id")
                    if csid in sample_syms:
                        candidate_edges.add((csid, sid))

    gt_keys = set(gt_edges.keys())
    tp_conf = gt_keys & confirmed_edges
    recall = (len(tp_conf) / len(gt_keys)) if gt_keys else 1.0
    precision = (len(tp_conf) / len(confirmed_edges)) if confirmed_edges else 1.0
    missed = [gt_edges[k] for k in sorted(gt_keys - confirmed_edges)]
    union_edges = confirmed_edges | candidate_edges
    tp_union = gt_keys & union_edges
    return {
        "callees_queried": len(callees),
        "gt_edges": len(gt_keys),
        "confirmed_in_sample_edges": len(confirmed_edges),
        "true_positives": len(tp_conf),
        "false_negatives": len(missed),
        "recall": round(recall, 6),
        "precision": round(precision, 6),
        "candidate_callers_reported": saw_candidates,
        "candidate_in_sample_edges": len(candidate_edges) if saw_candidates else None,
        "recall_with_candidates": round((len(tp_union) / len(gt_keys)) if gt_keys else 1.0, 6) if saw_candidates else None,
        "precision_with_candidates": round((len(tp_union) / len(union_edges)) if union_edges else 1.0, 6) if saw_candidates else None,
        "missed_sample": missed[:20],
    }


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--server", default=os.environ.get("SACE_SERVER", "http://127.0.0.1:8442"))
    p.add_argument("--ca-pem", default=os.environ.get("SACE_CA_PEM"))
    p.add_argument("--token-file", default=os.environ.get("SACE_TOKEN_FILE"))
    p.add_argument("--repo", default="command")
    p.add_argument("--ref", default="main")
    p.add_argument("--prefix", action="append", help="Directory prefix (default: Orders/Kiosk/ACME dirs)")
    p.add_argument("--max-files", type=int, default=322)
    p.add_argument("--min-recall", type=float, default=0.98)
    p.add_argument("--checkout")
    p.add_argument("--ts-module")
    p.add_argument("--node-bin", default="node")
    p.add_argument("--json-out")
    p.add_argument("--sgp-bin", default="sgp")
    p.add_argument("--transport", choices=["auto", "http", "sgp"], default="auto")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    token = load_bearer_token(args.token_file)
    url = sgp_endpoint(args.server, args.repo)
    if args.ca_pem:
        os.environ["SACE_CA_PEM"] = args.ca_pem
    os.environ["SACE_SGP_BIN"] = args.sgp_bin
    os.environ["SACE_ORACLE_TRANSPORT"] = args.transport
    ssl_ctx = ssl.create_default_context(cafile=args.ca_pem) if args.ca_pem and url.startswith("https") else None
    session = f"oracle-{uuid.uuid4().hex[:12]}"
    prefixes: list[str] = []
    for raw in args.prefix or []:
        prefixes.extend(part.strip() for part in raw.split(",") if part.strip())

    list_res = post_sgp(url, token, session, ssl_ctx, [{"op": "list", "paths_only": True, "limit": 100000, "max_bytes": 16000000}], args.ref)
    all_paths = [p for p in list_res["steps"][0]["result"].get("containers", []) if isinstance(p, str)]
    sampled = select_ts_paths(all_paths, prefixes, args.max_files)
    if not sampled:
        raise SystemExit("no .ts files matched the selected prefixes")

    files, maps, non_synthetic = fetch_containers(url, token, session, ssl_ctx, args.ref, sampled)
    compiler_opts = load_tsconfig_options(url, token, session, ssl_ctx, args.ref, args.checkout)
    ts_out = run_ts_oracle(args.node_bin, files, maps, non_synthetic, compiler_opts, args.checkout, args.ts_module)
    metrics = evaluate_oracle(url, token, session, ssl_ctx, args.ref, ts_out["edges"], non_synthetic)
    passed = metrics["recall"] >= args.min_recall

    print(
        f"| Metric | Value |\n| ------ | ----- |\n"
        f"| Sampled `.ts` files | {len(files)} |\n"
        f"| Property/method call sites | {ts_out['call_sites_scanned']} |\n"
        f"| Ground-truth edges | {metrics['gt_edges']} |\n"
        f"| SACE confirmed TP | {metrics['true_positives']} |\n"
        f"| Recall (`callers`) | {metrics['recall']:.4f} (min {args.min_recall:.4f}) |\n"
        f"| Precision (`callers`) | {metrics['precision']:.4f} |\n"
        f"| Status | **{'PASS' if passed else 'FAIL'}** |"
    )
    if metrics["candidate_callers_reported"]:
        print(
            f"Candidate callers: edges={metrics['candidate_in_sample_edges']}, "
            f"recall_with_candidates={metrics['recall_with_candidates']:.4f}, "
            f"precision_with_candidates={metrics['precision_with_candidates']:.4f}"
        )
    if args.json_out:
        Path(args.json_out).write_text(
            json.dumps({"ok": passed, "sampled_files": len(files), **metrics}, indent=2),
            encoding="utf-8",
        )
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
