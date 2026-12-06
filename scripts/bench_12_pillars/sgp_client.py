"""Direct SGP transport and operation helpers shared by the benchmark scripts."""

from __future__ import annotations

import http.client
import json
import threading
import time
import urllib.parse
import uuid

OPERATIONS = {
    "head": "head",
    "list_containers": "list",
    "search_symbols": "search",
    "read_container": "read",
    "read_symbol": "read",
    "callers": "callers",
    "begin_tx": "rebase",
    "write_symbol": "edit",
    "replace_in_symbol": "edit",
    "rename_symbol": "rename",
    "move_symbol": "move",
    "create_container": "create",
    "create_symbol": "create",
    "delete_container": "delete",
    "write_file": "write_file",
    "rebase_tx": "rebase",
    "abort": "abort",
    "preview_tx": "preview",
    "commit": "commit",
    "run_tests": "test",
    "find_impacted_tests": "impacted",
    "create_branch": "branch",
    "preview_merge": "merge",
    "merge_branches": "merge",
    "diff_refs": "diff",
    "export_pr": "pr",
    "export_git": "export_git",
    "gc_sweep": "gc",
}


def operation_step(operation, arguments):
    step = dict(arguments, op=OPERATIONS[operation])
    if operation == "read_symbol":
        step["target"] = step.pop("symbol_id")
        step.update(scope="symbol", bodies=True)
    elif operation in {"read_container", "create_container", "delete_container"}:
        step["scope"] = "container"
    elif operation == "create_symbol":
        step["scope"] = "symbol"
    elif operation == "create_branch":
        step["action"] = "create"
    elif operation == "preview_merge":
        step["dry_run"] = True
    return step


class SgpClient:
    """One isolated HTTP session and keep-alive connection per calling thread."""

    def __init__(self, url, token, *, ref="main", client_name="benchmark"):
        self.url = url
        self._url = urllib.parse.urlsplit(url)
        if self._url.scheme not in {"http", "https"} or not self._url.path.endswith("/sgp"):
            raise ValueError("expected a direct HTTP SGP endpoint")
        self._token = token
        self._ref = ref
        self._client_name = client_name
        self._local = threading.local()

    def _request(self, method, path, payload=None):
        conn = getattr(self._local, "connection", None)
        if conn is None:
            connect = http.client.HTTPSConnection if self._url.scheme == "https" else http.client.HTTPConnection
            conn = connect(self._url.netloc, timeout=600)
            self._local.connection = conn
            self._local.session = uuid.uuid4().hex
        headers = {
            "Authorization": f"Bearer {self._token}",
            "Accept": "application/json",
            "X-Sace-Session": self._local.session,
            "X-Sace-Client": self._client_name,
        }
        body = None
        if payload is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(payload)
        try:
            conn.request(method, path, body, headers)
            response = conn.getresponse()
            raw = response.read()
            self._local.session = response.getheader("X-Sace-Session", self._local.session)
        except (OSError, http.client.HTTPException):
            conn.close()
            raise
        try:
            reply = json.loads(raw)
        except ValueError as exc:
            raise RuntimeError(f"HTTP {response.status}: invalid SACE response") from exc
        if not isinstance(reply, dict):
            raise RuntimeError(f"HTTP {response.status}: expected an object from SACE")
        return response.status, reply

    def _pipeline(self, steps, tx):
        # @sace-calls SgpClient._request
        path = urllib.parse.urlunsplit(("", "", self._url.path, self._url.query, ""))
        return self._request("POST", path, {"tx": tx, "steps": steps})

    def _rest(self, operation, args):
        # @sace-calls SgpClient._request
        root = self._url.path.removesuffix("/sgp")
        if operation == "log_commits":
            query = urllib.parse.urlencode(dict(args, ref=args.get("ref", self._ref)))
            status, reply = self._request("GET", f"{root}/commits?{query}")
        else:
            name = urllib.parse.quote(args["name"], safe="/")
            status, reply = self._request("DELETE", f"{root}/branches/{name}")
        if not 200 <= status < 300:
            return {"ok": False, "http_status": status, "error": reply.get("error", reply)}
        return {"ok": True, "result": reply["result"]}

    @staticmethod
    def _failure(status, reply):
        result = reply.get("result") or {}
        error = reply.get("error") or result.get("error") or reply
        detail = error.get("detail") if isinstance(error, dict) else None
        return {
            "ok": False, "http_status": status, "error": error,
            "result": detail if isinstance(detail, dict) else error,
            "warnings": reply.get("warnings", {}),
        }

    def call(self, operation, arguments):
        """Return a benchmark operation result or a server refusal with its details."""
        # @sace-calls operation_step
        # @sace-calls SgpClient._rest
        # @sace-calls SgpClient._pipeline
        # @sace-calls SgpClient._failure
        # @sace-calls SgpClient._wait_for_test
        args = dict(arguments)
        if operation in {"log_commits", "delete_branch"}:
            return self._rest(operation, args)

        tx = {"keep_tx_on_error": operation != "begin_tx"}
        tx_id = args.pop("tx_id", None)
        if tx_id is not None:
            tx["tx_id"] = tx_id
        else:
            tx["ref"] = args.pop("ref", self._ref)
        if operation == "stage_batch":
            steps = [operation_step(item["op"], {k: v for k, v in item.items() if k != "op"})
                     for item in args["ops"]]
        else:
            if operation == "begin_tx":
                tx.update(args)
                args = {}
            if operation in {"write_symbol", "replace_in_symbol", "move_symbol"}:
                tx["validate"] = True
            if operation == "commit":
                # The benchmarks measure rebase and retry attempts explicitly.
                tx["auto_rebase"] = False
            steps = [operation_step(operation, args)]
        status, reply = self._pipeline(steps, tx)
        if status != 200 or not reply.get("ok"):
            failure = self._failure(status, reply)
            detail = failure["result"]
            if operation == "run_tests" and isinstance(detail, dict) and detail.get("passed") is False \
                    and isinstance(detail.get("exit_code"), int):
                # A completed red test is an observation; transport and runner failures are errors.
                return {**failure, "ok": True}
            return failure

        result = reply["result"]
        if operation == "stage_batch":
            value = {"results": result["steps"]}
        elif operation == "begin_tx":
            value = {"tx_id": result["tx_id"]}
        else:
            value = result["steps"][0]["result"]
            if operation == "read_symbol":
                value = value["symbols"][0]
            if operation == "run_tests" and value.get("status") in {"queued", "running"}:
                return self._wait_for_test(value["job_id"], tx, arguments.get("timeout_ms", 300_000))
        return {"ok": True, "warnings": reply.get("warnings", {}), "result": value}

    def _wait_for_test(self, job_id, tx, timeout_ms):
        # @sace-calls SgpClient._pipeline
        # @sace-calls SgpClient._failure
        deadline = time.monotonic() + timeout_ms / 1000 + 300
        while time.monotonic() < deadline:
            status, reply = self._pipeline([{"op": "test_status", "job_id": job_id}], tx)
            if status != 200 or not reply.get("ok"):
                return self._failure(status, reply)
            value = reply["result"]["steps"][0]["result"]
            if value.get("status") not in {"queued", "running"}:
                if "test" not in value:
                    return {"ok": False, "error": value}
                return {"ok": True, "result": value["test"]}
            time.sleep(0.1)
        raise TimeoutError("SGP test job did not finish")
