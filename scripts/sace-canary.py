#!/usr/bin/env python3
"""Automated real-repo SACE canary gate (Gate 5) over a live SGP server.

Runs Checks 1-7 on throwaway SACE branches, leaving `main` and the local
Git checkout clean before and after execution. Stdlib only.
"""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
import http.client
import json
import os
import posixpath
import shlex
import shutil
import ssl
import subprocess
import sys
import time
import urllib.parse
import uuid


class CanaryFailure(RuntimeError):
    """Raised when an SGP call or canary assertion fails."""

    def __init__(self, message: str, diagnostics: list[str] | None = None) -> None:
        self.diagnostics = (diagnostics or [])[:5]
        if self.diagnostics:
            message = f"{message}: {'; '.join(self.diagnostics)}"
        super().__init__(message)


@dataclass
class CheckResult:
    id: int
    name: str
    status: str
    duration_s: float
    metrics: dict[str, object] = field(default_factory=dict)
    detail: str = ""


def read_token(token_file: str | None) -> str:
    if token_file:
        with open(token_file, "r", encoding="utf-8") as fh:
            token = fh.read().strip()
        if not token:
            raise CanaryFailure(f"empty token file: {token_file}")
        return token
    env_tok = os.environ.get("SACE_TOKEN", "").strip()
    if env_tok:
        return env_tok
    default_path = os.path.expanduser("~/.sace/token")
    if os.path.isfile(default_path):
        with open(default_path, "r", encoding="utf-8") as fh:
            return fh.read().strip()
    raise CanaryFailure("missing bearer token: pass --token-file or set $SACE_TOKEN")


def resolve_urls(server: str, repo: str) -> tuple[str, str, str]:
    parsed = urllib.parse.urlsplit(server.strip())
    if parsed.scheme not in {"http", "https"} or not parsed.netloc:
        raise CanaryFailure(f"invalid --server URL: {server}")
    suffix = f"/v1/repos/{repo}/sgp"
    path = parsed.path.rstrip("/")
    if path.endswith("/sgp"):
        sgp_path = path
        origin = urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, "", "", ""))
    elif path in {"", "/"}:
        sgp_path = suffix
        origin = urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, "", "", ""))
    else:
        raise CanaryFailure(f"--server must be an origin or /v1/repos/<repo>/sgp URL: {server}")
    rest_root = sgp_path.removesuffix("/sgp")
    return origin, sgp_path, rest_root


def build_ssl_context(ca_pem: str | None) -> ssl.SSLContext | None:
    if ca_pem:
        return ssl.create_default_context(cafile=ca_pem)
    return None


class CanarySgpClient:
    """Keep-alive HTTPS/HTTP SGP client with throwaway-branch & tx tracking."""

    def __init__(
        self,
        server: str,
        repo: str,
        token: str,
        ca_pem: str | None,
        *,
        sgp_bin: str = "sgp",
        transport: str = "auto",
    ) -> None:
        self.origin, self.sgp_path, self.rest_root = resolve_urls(server, repo)
        self.parsed = urllib.parse.urlsplit(self.origin)
        self.repo = repo
        self.token = token
        self.ca_pem = ca_pem
        self.sgp_bin = sgp_bin
        self.transport = transport
        self.ssl_ctx = build_ssl_context(ca_pem) if self.parsed.scheme == "https" else None
        self.session_id = f"canary-{uuid.uuid4().hex[:12]}"
        self.conn: http.client.HTTPConnection | None = None
        self.created_branches: list[str] = []
        self.open_txs: set[int] = set()


    def _connect(self) -> http.client.HTTPConnection:
        if self.conn is None:
            if self.parsed.scheme == "https":
                self.conn = http.client.HTTPSConnection(
                    self.parsed.netloc, timeout=600, context=self.ssl_ctx
                )
            else:
                self.conn = http.client.HTTPConnection(self.parsed.netloc, timeout=600)
        return self.conn

    def _http_json(self, method: str, path: str, payload: dict | None) -> tuple[int, dict]:
        # @sace-calls CanarySgpClient._connect
        headers = {
            "Authorization": f"Bearer {self.token}",
            "Accept": "application/json",
            "X-Sace-Session": self.session_id,
            "X-Sace-Client": "sace-canary",
        }
        body = None
        if payload is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(payload)
        for attempt in range(5):
            conn = self._connect()
            try:
                conn.request(method, path, body, headers)
                resp = conn.getresponse()
                raw = resp.read()
                self.session_id = resp.getheader("X-Sace-Session", self.session_id)
            except (OSError, http.client.HTTPException):
                conn.close()
                self.conn = None
                if attempt == 4:
                    raise
                time.sleep(0.5 * (attempt + 1))
                continue
            data = json.loads(raw) if raw else {}
            if resp.status in {429, 503} and attempt < 4:
                retry_ms = _extract_retry_ms(data) or 1000
                time.sleep(min(retry_ms / 1000.0, 10.0))
                continue
            return resp.status, data
        raise CanaryFailure("SGP HTTP request failed after retries")

    def pipeline(self, steps: list[dict], tx: dict) -> dict:
        # @sace-calls CanarySgpClient._http_json
        # @sace-calls _diagnostic_messages
        if not steps:
            raise CanaryFailure("SGP pipeline steps must not be empty")

        def run_sgp_cli() -> tuple[int, dict]:
            env = dict(os.environ)
            env["SACE_TOKEN"] = self.token
            if self.ca_pem:
                env["SACE_CA_PEM"] = self.ca_pem
            proc = subprocess.run(
                [
                    self.sgp_bin,
                    "--server",
                    self.origin,
                    "--repo",
                    self.repo,
                    "--no-tx",
                    "--session",
                    self.session_id,
                    "run",
                ],
                input=json.dumps({"tx": tx, "steps": steps}),
                text=True,
                capture_output=True,
                env=env,
                timeout=300,
            )
            raw = proc.stdout.strip()
            if not raw:
                raise CanaryFailure(f"sgp run exited {proc.returncode}: {proc.stderr.strip()}")
            try:
                reply = json.loads(raw)
            except json.JSONDecodeError as exc:
                raise CanaryFailure(
                    f"sgp run invalid JSON (rc={proc.returncode}): {raw[:200]} {proc.stderr.strip()[:200]}"
                ) from exc
            return (200 if reply.get("ok") else 400), reply

        for attempt in range(5):
            if self.transport == "sgp":
                status, reply = run_sgp_cli()
            else:
                try:
                    status, reply = self._http_json("POST", self.sgp_path, {"tx": tx, "steps": steps})
                except ssl.SSLError:
                    if self.transport != "auto":
                        raise
                    self.transport = "sgp"
                    status, reply = run_sgp_cli()
            if status == 200 and reply.get("ok"):
                res = reply["result"]
                if res.get("tx_alive") and isinstance(res.get("tx_id"), int):
                    self.open_txs.add(res["tx_id"])
                elif isinstance(tx.get("tx_id"), int) and res.get("tx_alive") is False:
                    self.open_txs.discard(tx["tx_id"])
                return res
            retry_ms = _extract_retry_ms(reply)
            if retry_ms is not None and attempt < 4:
                time.sleep(min(retry_ms / 1000.0, 10.0))
                continue
            err = _format_sgp_error(reply, status)
            raise CanaryFailure(err, _diagnostic_messages(reply))
        raise CanaryFailure("SGP pipeline exhausted retries")


    def step(self, op: str, args: dict, *, ref: str = "main", tx_id: int | None = None) -> dict:
        # @sace-calls CanarySgpClient.pipeline
        # @sace-calls CanarySgpClient._poll_test
        tx: dict[str, object] = {"keep_tx_on_error": True}
        if tx_id is not None:
            tx["tx_id"] = tx_id
        else:
            tx["ref"] = ref
        res = self.pipeline([dict(args, op=op)], tx)
        out = res["steps"][0]["result"]
        if op == "test" and out.get("status") in {"queued", "running"}:
            return self._poll_test(out["job_id"], tx)
        return out

    def _poll_test(self, job_id: str, tx: dict) -> dict:
        # @sace-calls CanarySgpClient.pipeline
        deadline = time.monotonic() + 600.0
        while time.monotonic() < deadline:
            res = self.pipeline([{"op": "test_status", "job_id": job_id, "wait_ms": 2000}], tx)
            out = res["steps"][0]["result"]
            if out.get("status") not in {"queued", "running"}:
                if "test" in out:
                    return out["test"]
                return out
            time.sleep(0.1)
        raise CanaryFailure(f"test job {job_id} timed out")

    def open_tx_step(
        self,
        op: str,
        args: dict,
        *,
        ref: str = "main",
        intent: str = "canary",
    ) -> tuple[int, dict]:
        # @sace-calls CanarySgpClient.pipeline
        # @sace-calls CanarySgpClient._poll_test
        tx: dict[str, object] = {"ref": ref, "intent": intent, "keep_tx_on_error": True}
        res = self.pipeline([dict(args, op=op)], tx)
        tx_id = res.get("tx_id")
        if not isinstance(tx_id, int):
            raise CanaryFailure(f"{op} returned no tx_id: {res}")
        if res.get("tx_alive") is not False:
            self.open_txs.add(tx_id)
        out = res["steps"][0]["result"]
        if op == "test" and out.get("status") in {"queued", "running"}:
            return tx_id, self._poll_test(out["job_id"], {"tx_id": tx_id, "keep_tx_on_error": True})
        return tx_id, out

    def abort_tx(self, tx_id: int) -> None:
        try:
            self.pipeline([{"op": "abort"}], {"tx_id": tx_id})
        finally:
            self.open_txs.discard(tx_id)

    def create_branch(self, name: str, from_ref: str = "main") -> None:
        self.step(
            "branch",
            {"action": "create", "name": name, "from_ref": from_ref, "reason": "experiment"},
            ref=from_ref,
        )
        self.created_branches.append(name)

    def delete_branch(self, name: str) -> None:
        """Delete a canary branch, raising `CanaryFailure` rather than ever leaking it."""
        # @sace-calls CanarySgpClient._http_json
        # @sace-calls CanarySgpClient.pipeline
        if self.transport != "sgp":
            quoted = urllib.parse.quote(name, safe="/")
            try:
                status, reply = self._http_json("DELETE", f"{self.rest_root}/branches/{quoted}", None)
            except ssl.SSLError:
                if self.transport != "auto":
                    raise
                self.transport = "sgp"
            else:
                if status not in {200, 204, 404}:
                    raise CanaryFailure(f"delete_branch {name} HTTP {status}: {reply}")
                return
        try:
            res = self.pipeline([{"op": "branch", "action": "delete", "name": name}], {"ref": "main"})
        except CanaryFailure as exc:
            if f"branch not found: {name}" in str(exc):
                return
            raise
        out = res["steps"][0]["result"]
        if out.get("deleted") != name:
            raise CanaryFailure(f"delete_branch {name} was not confirmed: {out}")

    def cleanup(self) -> list[str]:
        # @sace-calls CanarySgpClient.abort_tx
        # @sace-calls CanarySgpClient.delete_branch
        errors: list[str] = []
        for tx_id in sorted(list(self.open_txs)):
            try:
                self.abort_tx(tx_id)
            except Exception as exc:
                errors.append(f"abort tx {tx_id}: {exc}")
        for branch in reversed(self.created_branches):
            try:
                self.delete_branch(branch)
            except Exception as exc:
                errors.append(f"delete branch {branch}: {exc}")
        self.created_branches.clear()
        return errors


def _extract_retry_ms(reply: dict) -> int | None:
    for path in (
        ("retry_after_ms",),
        ("error", "retry_after_ms"),
        ("result", "error", "retry_after_ms"),
        ("error", "data", "retry_after_ms"),
    ):
        cur: object = reply
        for key in path:
            cur = cur.get(key) if isinstance(cur, dict) else None
        if isinstance(cur, int):
            return cur
    return None


def _format_sgp_error(reply: dict, status: int) -> str:
    err = reply.get("error") or (reply.get("result") or {}).get("error") or reply
    if isinstance(err, dict):
        code = err.get("code", status)
        reason = err.get("reason") or err.get("message") or json.dumps(err)
        return f"SGP error ({code}): {reason}"
    return f"SGP HTTP {status}: {err}"


def _diagnostic_messages(reply: object) -> list[str]:
    """The first five diagnostics found anywhere in an SGP error reply."""
    found: dict[str, None] = {}
    pending = [reply]
    while pending and len(found) < 5:
        cur = pending.pop()
        if isinstance(cur, list):
            pending.extend(reversed(cur))
        elif isinstance(cur, dict):
            for key, value in cur.items():
                if not (key.endswith("diagnostics") and isinstance(value, list)):
                    pending.append(value)
                    continue
                for item in value:
                    if isinstance(item, dict) and item.get("message"):
                        owner = item.get("symbol_id")
                        found[f"{owner}: {item['message']}" if owner else str(item["message"])] = None
    return list(found)[:5]


def git_status_porcelain(checkout: str) -> str:
    proc = subprocess.run(
        ["git", "-C", checkout, "status", "--porcelain"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise CanaryFailure(f"git status failed: {proc.stderr.strip()}")
    return proc.stdout.strip()


def read_rss_kb(pid: int) -> int | None:
    proc_status = f"/proc/{pid}/status"
    if os.path.isfile(proc_status):
        with open(proc_status, "r", encoding="utf-8") as fh:
            for line in fh:
                if line.startswith("VmRSS:"):
                    parts = line.split()
                    if len(parts) >= 2 and parts[1].isdigit():
                        return int(parts[1])
    proc = subprocess.run(
        ["ps", "-o", "rss=", "-p", str(pid)],
        capture_output=True,
        text=True,
        check=False,
    )
    val = proc.stdout.strip()
    return int(val) if proc.returncode == 0 and val.isdigit() else None


def resolve_container_path(client: CanarySgpClient, target: str, ref: str) -> str:
    if "/" in target:
        return target.lstrip("./")
    res = client.step("list", {"paths_only": True, "limit": 100000, "max_bytes": 16000000}, ref=ref)
    paths = [p for p in res.get("containers", []) if isinstance(p, str)]
    matches = [p for p in paths if posixpath.basename(p) == target or p.endswith("/" + target)]
    if not matches:
        raise CanaryFailure(f"container not found in {ref}: {target}")
    return sorted(matches, key=lambda p: (len(p), p))[0]


def resolve_vitest_config(client: CanarySgpClient, test_path: str, explicit: str | None, ref: str) -> str:
    if explicit is not None:
        return explicit
    res = client.step("list", {"paths_only": True, "limit": 100000, "max_bytes": 16000000}, ref=ref)
    paths = set(p for p in res.get("containers", []) if isinstance(p, str))
    cur = posixpath.dirname(test_path)
    while True:
        for name in ("vitest.config.ts", "vitest.config.mts", "vitest.config.js", "vitest.config.mjs"):
            cand = f"{cur}/{name}" if cur else name
            if cand in paths:
                return cand
        if not cur:
            break
        cur = posixpath.dirname(cur)
    return "vitest.config.ts"


def find_symbol(client: CanarySgpClient, name: str, ref: str, *, kind: str | None = None) -> dict:
    kwargs: dict[str, object] = {"query": name, "mode": "exact", "limit": 50}
    if kind:
        kwargs["kind"] = kind
    res = client.step("search", kwargs, ref=ref)
    matches = [m for m in res.get("matches", []) if m.get("name") == name]
    if not matches and kind:
        res = client.step("search", {"query": name, "mode": "exact", "limit": 50}, ref=ref)
        matches = [m for m in res.get("matches", []) if m.get("name") == name]
    if not matches:
        raise CanaryFailure(f"symbol not found: {name} on {ref}")
    return matches[0]


def read_symbol_body(
    client: CanarySgpClient, symbol_id: str, *, ref: str | None = None, tx_id: int | None = None
) -> dict:
    args: dict[str, object] = {"target": symbol_id}
    if tx_id is not None:
        res = client.step("read", args, tx_id=tx_id)
    else:
        res = client.step("read", args, ref=ref or "main")
    syms = res.get("symbols", [])
    if not syms:
        raise CanaryFailure(f"read returned no symbol for {symbol_id}")
    return syms[0]


def harmless_ts_comment_edit(body: str, tag: str) -> str:
    marker = f"/* {tag} */"
    if "{\n" in body:
        return body.replace("{\n", f"{{\n  // {tag}\n", 1)
    if "{" in body:
        return body.replace("{", f"{{ {marker} ", 1)
    if body.rstrip().endswith(";"):
        idx = body.rfind(";")
        return f"{body[:idx]} {marker}{body[idx:]}"
    return f"{body}\n// {tag}"


def stage_harmless_edit(
    client: CanarySgpClient,
    ref: str,
    symbol_id: str,
    tag: str,
    *,
    intent: str = "canary",
) -> int:
    entry = read_symbol_body(client, symbol_id, ref=ref)
    body = entry["symbol"]["body"]
    new_body = harmless_ts_comment_edit(body, tag)
    if new_body == body:
        raise CanaryFailure(f"failed to synthesize harmless edit for {symbol_id}")
    tx_id, _ = client.open_tx_step("edit", {"target": symbol_id, "body": new_body}, ref=ref, intent=intent)
    return tx_id
def has_error_diagnostics(payload: dict) -> list[str]:
    errs: list[str] = []
    for key in ("diagnostics", "head_diagnostics", "advisory_diagnostics"):
        for item in payload.get(key) or []:
            if isinstance(item, dict) and item.get("severity") == "error":
                errs.append(item.get("message") or json.dumps(item))
    return errs


def check_1_pre(client: CanarySgpClient, checkout: str | None) -> tuple[str, str]:
    head = client.step("head", {}, ref="main")
    commit_id = head.get("commit_id")
    if not commit_id or not head.get("snapshot_id"):
        raise CanaryFailure(f"head returned incomplete response: {head}")
    if not checkout:
        raise CanaryFailure("--checkout is required for Check 1 clean-git verification")
    dirty = git_status_porcelain(checkout)
    if dirty:
        raise CanaryFailure(f"checkout dirty before canary: {dirty.splitlines()[0]}")
    return str(commit_id), str(head["snapshot_id"])


def check_2_cache_and_slot(client: CanarySgpClient, branch: str, args: argparse.Namespace) -> CheckResult:
    t0 = time.perf_counter()
    test_path = resolve_container_path(client, args.vitest_test, branch)
    config_path = resolve_vitest_config(client, test_path, args.vitest_config, branch)
    base_cmd = shlex.split(args.vitest_cmd)
    argv = [*base_cmd, "--config", config_path, test_path] if config_path else [*base_cmd, test_path]
    run1 = client.step("test", {"command": argv}, ref=branch)
    if not run1.get("passed"):
        raise CanaryFailure(f"cold vitest run failed: {run1.get('stderr', '')[-400:]}")
    run2 = client.step("test", {"command": argv}, ref=branch)
    if not run2.get("passed") or run2.get("cached") is not True:
        raise CanaryFailure(
            f"repeat run expected passed=True, cached=True; got passed={run2.get('passed')}, cached={run2.get('cached')}"
        )
    tx_doc, _ = client.open_tx_step(
        "write_file",
        {"path": args.cache_note_path, "content": f"# Canary Note\nrun={uuid.uuid4().hex}\n", "overwrite": True},
        ref=branch,
        intent="canary-unrelated-doc",
    )
    client.step("commit", {"message": "canary: unrelated doc"}, tx_id=tx_doc)
    run3 = client.step("test", {"command": argv}, ref=branch)
    cloned3 = int(run3.get("cloned_files", 0))
    if not run3.get("passed") or run3.get("cached") is not True or cloned3 > 1:
        raise CanaryFailure(
            f"unrelated-commit rerun expected passed=True, cached=True, cloned_files<=1; got passed={run3.get('passed')}, cached={run3.get('cached')}, cloned_files={cloned3}"
        )
    sym = find_symbol(client, args.pickup_symbol, branch)
    tx_edit = stage_harmless_edit(
        client,
        branch,
        sym["symbol_id"],
        f"canary-cache-{uuid.uuid4().hex[:6]}",
        intent="canary-code-edit",
    )
    client.step("commit", {"message": "canary: edit pickupWindowIsChronological"}, tx_id=tx_edit)
    run4 = client.step("test", {"command": argv}, ref=branch)
    if not run4.get("passed") or run4.get("cached") is not False:
        raise CanaryFailure(
            f"post-edit rerun expected passed=True, cached=False; got passed={run4.get('passed')}, cached={run4.get('cached')}"
        )
    return CheckResult(
        id=2,
        name="Test cache + warm slot",
        status="PASS",
        duration_s=time.perf_counter() - t0,
        metrics={
            "test_path": test_path,
            "config_path": config_path,
            "cold_cached": bool(run1.get("cached")),
            "repeat_cached": bool(run2.get("cached")),
            "doc_cached": bool(run3.get("cached")),
            "doc_cloned_files": cloned3,
            "edit_cached": bool(run4.get("cached")),
            "edit_passed": bool(run4.get("passed")),
        },
        detail=f"repeat cached=True, doc cached=True (cloned={cloned3}), edit cached=False passed=True",
    )
def check_3_impacted(client: CanarySgpClient, branch: str, args: argparse.Namespace) -> CheckResult:
    t0 = time.perf_counter()
    sym = find_symbol(client, args.pickup_symbol, branch)
    tx_id = stage_harmless_edit(
        client,
        branch,
        sym["symbol_id"],
        f"canary-impact-{uuid.uuid4().hex[:6]}",
        intent="canary-impacted",
    )
    try:
        plan = client.step("impacted", {}, tx_id=tx_id)
    finally:
        client.abort_tx(tx_id)
    fallback = plan.get("fallback_to_full")
    tests = [t.get("path", "") for t in plan.get("tests", []) if isinstance(t, dict)]
    target_name = posixpath.basename(args.vitest_test)
    hit = any(p == args.vitest_test or p.endswith("/" + target_name) or p == target_name for p in tests)
    if fallback is not False:
        raise CanaryFailure(f"impacted returned fallback_to_full={fallback} ({plan.get('fallback_reason')})")
    if not hit:
        raise CanaryFailure(f"{target_name} missing from impacted tests: {tests[:10]}")
    return CheckResult(
        id=3,
        name="Impacted narrowing",
        status="PASS",
        duration_s=time.perf_counter() - t0,
        metrics={"fallback_to_full": False, "selected_count": len(tests), "tests": tests},
        detail=f"fallback_to_full=False, selected={len(tests)} ({target_name} included)",
    )
def check_4_rename(client: CanarySgpClient, branch: str, args: argparse.Namespace) -> CheckResult:
    t0 = time.perf_counter()
    sym = find_symbol(client, args.rename_old, branch, kind="class")
    ctr_path = sym["path"]
    tx_id, ren = client.open_tx_step(
        "rename",
        {"target": sym["symbol_id"], "new_name": args.rename_new},
        ref=branch,
        intent="canary-rename",
    )
    ren_errs = has_error_diagnostics(ren)
    if ren_errs:
        raise CanaryFailure(f"rename produced error diagnostics: {ren_errs[:3]}")
    commit_res = client.step("commit", {"message": f"canary: rename {args.rename_old} -> {args.rename_new}"}, tx_id=tx_id)
    cmt_errs = has_error_diagnostics(commit_res)
    if cmt_errs:
        raise CanaryFailure(f"rename commit produced error diagnostics: {cmt_errs[:3]}")
    found_new = client.step("search", {"query": args.rename_new, "mode": "exact", "limit": 20}, ref=branch)
    new_hits = [m for m in found_new.get("matches", []) if m.get("name") == args.rename_new]
    if not new_hits:
        raise CanaryFailure(f"search {args.rename_new} returned 0 matches after rename")
    found_old = client.step("search", {"query": args.rename_old, "mode": "exact", "limit": 20}, ref=branch)
    old_hits = found_old.get("matches", [])
    if old_hits:
        raise CanaryFailure(f"search {args.rename_old} expected 0 hits, got {len(old_hits)}")
    method_selector = f"{ctr_path}::{args.rename_new}.{args.rename_method}"
    read_res = client.step("read", {"target": method_selector}, ref=branch)
    if not read_res.get("symbols"):
        raise CanaryFailure(f"read {method_selector} returned no symbols")
    return CheckResult(
        id=4,
        name="Class rename + metamorphic",
        status="PASS",
        duration_s=time.perf_counter() - t0,
        metrics={"new_hits": len(new_hits), "old_hits": len(old_hits), "method_selector": method_selector},
        detail=f"0 errors; new_hits={len(new_hits)}, old_hits=0, read {args.rename_new}.{args.rename_method} ok",
    )
def check_5_two_file_move(client: CanarySgpClient, branch: str, args: argparse.Namespace) -> CheckResult:
    t0 = time.perf_counter()
    path_a = resolve_container_path(client, args.move_file_a, branch)
    path_b = resolve_container_path(client, args.move_file_b, branch)
    moves = [
        {
            "from_path": path,
            "to_path": f"{posixpath.dirname(path)}/{args.move_subdir}/{posixpath.basename(path)}".lstrip("/"),
        }
        for path in (path_a, path_b)
    ]
    tx_id, plan_res = client.open_tx_step(
        "move",
        {"moves": moves, "dry_run": True},
        ref=branch,
        intent="canary-two-file-move",
    )
    if not plan_res.get("plan"):
        raise CanaryFailure(f"move dry_run returned no plan: {plan_res}")
    rss_before = read_rss_kb(args.server_pid) if args.server_pid else None
    t_stage = time.perf_counter()
    stage_res = client.step("move", {"moves": moves, "dry_run": False}, tx_id=tx_id)
    stage_s = time.perf_counter() - t_stage
    rss_after = read_rss_kb(args.server_pid) if args.server_pid else None
    stage_errs = has_error_diagnostics(stage_res)
    if stage_errs:
        raise CanaryFailure("move stage diagnostics", stage_errs)
    commit_res = client.step("commit", {"message": "canary: two-file mutually importing TS move"}, tx_id=tx_id)
    cmt_errs = has_error_diagnostics(commit_res)
    if cmt_errs:
        raise CanaryFailure("move commit diagnostics", cmt_errs)
    if stage_s >= args.move_max_stage_s:
        raise CanaryFailure(f"move stage took {stage_s:.2f}s >= {args.move_max_stage_s:.2f}s")
    rss_delta_mb = round((rss_after - rss_before) / 1024.0, 2) if rss_before is not None and rss_after is not None else None
    rss_note = f", rss_delta={rss_delta_mb:+.2f}MB" if rss_delta_mb is not None else ""
    return CheckResult(
        id=5,
        name="Two-file mutually importing move",
        status="PASS",
        duration_s=time.perf_counter() - t0,
        metrics={"stage_s": round(stage_s, 3), "rss_delta_mb": rss_delta_mb, "moves": moves},
        detail=f"stage={stage_s:.3f}s (<{args.move_max_stage_s:.1f}s){rss_note}, 0 errors",
    )
def check_6_callers(client: CanarySgpClient, _branch: str, args: argparse.Namespace) -> CheckResult:
    t0 = time.perf_counter()
    targets = [t.strip() for t in args.caller_targets.split(",") if t.strip()]
    must_confirm = {t.strip() for t in args.confirmed_caller_targets.split(",") if t.strip()}
    per_target: dict[str, dict] = {}
    # `tsc --lsp` boots on the first query: cap that one separately, then hold every target to the warm SLA.
    first = find_symbol(client, targets[0], "main")
    t_cold = time.perf_counter()
    client.step("callers", {"symbol_id": first["symbol_id"]}, ref="main")
    cold_boot_ms = round((time.perf_counter() - t_cold) * 1000.0, 2)
    if cold_boot_ms >= args.callers_cold_max_ms:
        raise CanaryFailure(f"callers cold boot took {cold_boot_ms:.1f}ms >= {args.callers_cold_max_ms:.1f}ms")
    for target in targets:
        sym = find_symbol(client, target, "main")
        t_call = time.perf_counter()
        res = client.step("callers", {"symbol_id": sym["symbol_id"]}, ref="main")
        ms = (time.perf_counter() - t_call) * 1000.0
        confirmed = len(res.get("callers") or [])
        candidates = len(res.get("candidate_callers") or [])
        total = confirmed + candidates
        per_target[target] = {
            "latency_ms": round(ms, 2),
            "confirmed": confirmed,
            "candidates": candidates,
            "total": total,
            "confirmed_required": target in must_confirm,
            "coverage": (res.get("coverage") or {}).get("status"),
        }
        if total == 0:
            raise CanaryFailure(f"{target} returned 0 callers (false orphan)")
        if target in must_confirm and confirmed == 0:
            raise CanaryFailure(f"{target} has 0 confirmed callers (candidates={candidates})")
        if ms >= args.callers_max_ms:
            raise CanaryFailure(f"{target} callers took {ms:.1f}ms >= {args.callers_max_ms:.1f}ms")
    summary = ", ".join(
        f"{k}={v['confirmed']} confirmed+{v['candidates']} candidates@{v['latency_ms']}ms"
        for k, v in per_target.items()
    )
    return CheckResult(
        id=6,
        name="Callers & false orphans",
        status="PASS",
        duration_s=time.perf_counter() - t0,
        metrics={"cold_boot_ms": cold_boot_ms, **per_target},
        detail=f"cold_boot={cold_boot_ms}ms; warm: {summary}",
    )


def pick_four_independent_orders_symbols(client: CanarySgpClient, branch: str, args: argparse.Namespace) -> list[dict]:
    if args.pr_targets:
        targets = [t.strip() for t in args.pr_targets.split(",") if t.strip()]
        if len(targets) != 4:
            raise CanaryFailure(f"--pr-targets must specify 4 targets, got {len(targets)}")
        return [read_symbol_body(client, t, ref=branch)["symbol"] | {"path": t.split("::")[0]} for t in targets]
    res = client.step("list", {"prefix": args.orders_prefix, "paths_only": True, "limit": 100000, "max_bytes": 16000000}, ref=branch)
    paths = [p for p in res.get("containers", []) if isinstance(p, str) and p.endswith(".ts")]
    orders_paths = [
        p
        for p in sorted(paths)
        if not any(s in p for s in (".test.", ".spec.", ".d.ts", "__tests__", "node_modules"))
        and (args.orders_prefix or "orders" in p.lower())
    ]
    picked: list[dict] = []
    picked_ids: set[str] = set()
    for path in orders_paths:
        outline = client.step("read", {"path": path}, ref=branch).get("outline", [])
        cands = [o for o in outline if o.get("kind") in {"function", "class", "const"} and not o.get("name", "").startswith("__")]
        if not cands:
            continue
        sym_id = cands[0]["symbol_id"]
        info = client.step("read", {"target": sym_id, "include_deps": True}, ref=branch)
        dep_ids = {d.get("symbol_id") for d in info.get("dependency_contracts", []) if isinstance(d, dict)}
        if dep_ids & picked_ids:
            continue
        callers = client.step("callers", {"symbol_id": sym_id}, ref=branch).get("callers", [])
        caller_ids = {c.get("symbol_id") for c in callers if isinstance(c, dict)}
        if caller_ids & picked_ids:
            continue
        picked_ids.add(sym_id)
        picked.append({"symbol_id": sym_id, "path": path, "name": cands[0]["name"]})
        if len(picked) == 4:
            return picked
    raise CanaryFailure(f"could only find {len(picked)} independent Orders symbols for Check 7")


def run_pr_stack_dry_run(client: CanarySgpClient, branch: str, args: argparse.Namespace) -> tuple[float, dict, str]:
    sgp_bin = shutil.which(args.sgp_bin)
    if sgp_bin:
        cmd = [sgp_bin, "--server", client.origin, "--repo", client.repo, "--ref", branch, "--session", client.session_id]
        if args.token_file:
            cmd.extend(["--token-file", args.token_file])
        else:
            cmd.extend(["--token", client.token])
        cmd.extend(["pr", "--stack", "--dry-run", "--json"])
        env = os.environ.copy()
        if client.ca_pem:
            env["SACE_CA_PEM"] = client.ca_pem
        t_pr = time.perf_counter()
        proc = subprocess.run(cmd, capture_output=True, text=True, env=env, check=False)
        wall_s = time.perf_counter() - t_pr
        if proc.returncode != 0:
            raise CanaryFailure(f"sgp pr --stack --dry-run failed: {proc.stderr.strip() or proc.stdout.strip()}")
        body = json.loads(proc.stdout)
        return wall_s, body["result"]["steps"][0]["result"], "cli"
    t_pr = time.perf_counter()
    res = client.step("pr", {"stack": True, "dry_run": True}, ref=branch)
    return time.perf_counter() - t_pr, res, "http"


def check_7_pr_stack(client: CanarySgpClient, pr_branch: str, args: argparse.Namespace) -> CheckResult:
    t0 = time.perf_counter()
    symbols = pick_four_independent_orders_symbols(client, pr_branch, args)
    for idx, sym in enumerate(symbols, start=1):
        tx_id = stage_harmless_edit(
            client,
            pr_branch,
            sym["symbol_id"],
            f"canary-slice-{idx}-{uuid.uuid4().hex[:6]}",
            intent=f"canary-pr-slice-{idx}",
        )
        client.step("commit", {"message": f"canary slice {idx}: {sym['name']}"}, tx_id=tx_id)
    wall_s, report, transport = run_pr_stack_dry_run(client, pr_branch, args)
    slices = report.get("slices") or []
    if len(slices) != 4:
        raise CanaryFailure(f"sgp pr --stack --dry-run expected 4 slices, got {len(slices)}")
    if wall_s >= args.pr_max_s:
        raise CanaryFailure(f"sgp pr --stack --dry-run took {wall_s:.2f}s >= {args.pr_max_s:.2f}s")
    return CheckResult(
        id=7,
        name="4-slice sgp pr --stack --dry-run",
        status="PASS",
        duration_s=time.perf_counter() - t0,
        metrics={"pr_wall_s": round(wall_s, 3), "slices": len(slices), "transport": transport},
        detail=f"slices=4, wall={wall_s:.3f}s (<{args.pr_max_s:.1f}s, {transport})",
    )
CHECK_SPECS: list[tuple[int, str, str]] = [
    (1, "health", "Health & clean git"),
    (2, "cache", "Test cache + warm slot"),
    (3, "impacted", "Impacted narrowing"),
    (4, "rename", "Class rename + metamorphic"),
    (5, "move", "Two-file mutually importing move"),
    (6, "callers", "Callers & false orphans"),
    (7, "pr", "4-slice sgp pr --stack --dry-run"),
]


def parse_only(raw_values: list[str] | None) -> set[int]:
    if not raw_values:
        return {cid for cid, _, _ in CHECK_SPECS}
    by_alias = {alias: cid for cid, alias, _ in CHECK_SPECS}
    selected: set[int] = set()
    for item in raw_values:
        for tok in item.split(","):
            key = tok.strip().lower()
            if not key:
                continue
            if key.isdigit() and int(key) in {cid for cid, _, _ in CHECK_SPECS}:
                selected.add(int(key))
            elif key in by_alias:
                selected.add(by_alias[key])
            else:
                raise CanaryFailure(f"unknown check selector in --only: {tok}")
    return selected


def format_markdown_table(results: list[CheckResult]) -> str:
    lines = [
        "| # | Check | Status | Duration | Key Metrics |",
        "| - | ----- | ------ | -------- | ----------- |",
    ]
    for r in sorted(results, key=lambda x: x.id):
        detail = " ".join(r.detail.split()).replace("|", "\\|")
        lines.append(f"| {r.id} | {r.name} | **{r.status}** | {r.duration_s:.2f}s | {detail} |")
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--server", default=os.environ.get("SACE_SERVER", "http://127.0.0.1:8442"))
    p.add_argument("--ca-pem", default=os.environ.get("SACE_CA_PEM"))
    p.add_argument("--token-file", default=os.environ.get("SACE_TOKEN_FILE"))
    p.add_argument("--repo", default="command")
    p.add_argument("--checkout")
    p.add_argument("--branch-prefix", default="eval/canary")
    p.add_argument("--json-out")
    p.add_argument("--only", action="append", help="Check numbers or names (health,cache,impacted,rename,move,callers,pr)")
    p.add_argument("--server-pid", type=int)
    p.add_argument("--vitest-cmd", default="npx vitest run")
    p.add_argument("--vitest-config", default=None)
    p.add_argument("--vitest-test", default="pickup-window.unit.test.ts")
    p.add_argument("--cache-note-path", default="docs/canary-cache-note.md")
    p.add_argument("--pickup-symbol", default="pickupWindowIsChronological")
    p.add_argument("--rename-old", default="NoOpReleaseUsageRefresh")
    p.add_argument("--rename-new", default="NoOpOrderReleaseUsageRefresh")
    p.add_argument("--rename-method", default="refreshOrders")
    p.add_argument("--move-file-a", default="list-order-executions.query.ts")
    p.add_argument("--move-file-b", default="resolve-execution-number-search.ts")
    p.add_argument("--move-subdir", default="__canary_moved__")
    p.add_argument("--move-max-stage-s", type=float, default=5.0)
    p.add_argument("--caller-targets", default="MeshSession.isOpen,MeshSession.speaks")
    p.add_argument(
        "--confirmed-caller-targets",
        default="MeshSession.isOpen",
        help="Caller targets that need at least one confirmed (not just candidate) caller",
    )
    p.add_argument("--callers-max-ms", type=float, default=300.0)
    p.add_argument("--callers-cold-max-ms", type=float, default=15000.0)
    p.add_argument("--orders-prefix", default="")
    p.add_argument("--pr-targets")
    p.add_argument("--pr-max-s", type=float, default=5.0)
    p.add_argument("--sgp-bin", default="sgp")
    p.add_argument("--transport", choices=["auto", "http", "sgp"], default="auto")
    return p
def run_check(cid: int, name: str, fn, *fn_args) -> CheckResult:
    t0 = time.perf_counter()
    try:
        return fn(*fn_args)
    except Exception as exc:
        diagnostics = getattr(exc, "diagnostics", None)
        return CheckResult(
            id=cid,
            name=name,
            status="FAIL",
            duration_s=time.perf_counter() - t0,
            metrics={"diagnostics": diagnostics} if diagnostics else {},
            detail=str(exc),
        )


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    enabled = parse_only(args.only)
    token = read_token(args.token_file)
    client = CanarySgpClient(args.server, args.repo, token, args.ca_pem, sgp_bin=args.sgp_bin, transport=args.transport)
    run_id = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ") + "-" + uuid.uuid4().hex[:6]
    work_branch = f"{args.branch_prefix}/{run_id}-work"
    pr_branch = f"{args.branch_prefix}/{run_id}-pr"
    results: list[CheckResult] = []
    main_head_before: str | None = None
    c1_t0 = time.perf_counter()
    c1_pre_err = ""
    try:
        if 1 in enabled:
            try:
                main_head_before, _ = check_1_pre(client, args.checkout)
            except Exception as exc:
                c1_pre_err = str(exc)
        else:
            main_head_before = client.step("head", {}, ref="main").get("commit_id")
        if enabled & {2, 3, 4, 5}:
            client.create_branch(work_branch, from_ref="main")
        for cid, cname in [
            (2, "Test cache + warm slot"),
            (3, "Impacted narrowing"),
            (4, "Class rename + metamorphic"),
            (5, "Two-file mutually importing move"),
            (6, "Callers & false orphans"),
        ]:
            if cid not in enabled:
                continue
            if cid == 2:
                results.append(run_check(cid, cname, check_2_cache_and_slot, client, work_branch, args))
            elif cid == 3:
                results.append(run_check(cid, cname, check_3_impacted, client, work_branch, args))
            elif cid == 4:
                results.append(run_check(cid, cname, check_4_rename, client, work_branch, args))
            elif cid == 5:
                results.append(run_check(cid, cname, check_5_two_file_move, client, work_branch, args))
            elif cid == 6:
                results.append(run_check(cid, cname, check_6_callers, client, "main", args))
        if 7 in enabled:
            client.create_branch(pr_branch, from_ref="main")
            results.append(run_check(7, "4-slice sgp pr --stack --dry-run", check_7_pr_stack, client, pr_branch, args))
    finally:
        cleanup_errors = client.cleanup()
        if 1 in enabled:
            c1_err = c1_pre_err
            if not c1_err and args.checkout:
                dirty_after = git_status_porcelain(args.checkout)
                if dirty_after:
                    c1_err = f"checkout dirty after canary: {dirty_after.splitlines()[0]}"
            if not c1_err and main_head_before:
                head_after = client.step("head", {}, ref="main").get("commit_id")
                if head_after != main_head_before:
                    c1_err = f"main moved: {main_head_before} -> {head_after}"
            if not c1_err and cleanup_errors:
                c1_err = "; ".join(cleanup_errors)
            results.append(
                CheckResult(
                    id=1,
                    name="Health & clean git",
                    status="FAIL" if c1_err else "PASS",
                    duration_s=time.perf_counter() - c1_t0,
                    metrics={"main_head": main_head_before, "cleanup_errors": cleanup_errors},
                    detail=c1_err or f"main={main_head_before} unchanged, git clean before & after",
                )
            )
        elif cleanup_errors:
            sys.stderr.write(f"cleanup warnings: {'; '.join(cleanup_errors)}\n")
    print(format_markdown_table(results))
    all_passed = bool(results) and all(r.status == "PASS" for r in results)
    if args.json_out:
        payload = {
            "ok": all_passed,
            "repo": args.repo,
            "branch_prefix": args.branch_prefix,
            "timestamp": datetime.now(timezone.utc).isoformat(),
            "checks": [asdict(r) for r in sorted(results, key=lambda x: x.id)],
        }
        with open(args.json_out, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, indent=2)
    return 0 if all_passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
