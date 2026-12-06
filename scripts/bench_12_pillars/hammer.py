"""sace-hammer integration: zero-LLM load and chaos runs attached to the benchmark report.

Each run boots a fresh sace-server on a tiny Python fixture repo, drives
`sace-hammer --json` at one agent count, and condenses its scorecard: ops/sec, commit-path
latency percentiles, peak server RSS, disk per landed commit, and lost writes (commits the
hammer reported as landed that the branch log does not contain).
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import tempfile
from collections.abc import Sequence
from pathlib import Path
from typing import Any

from .models import TrackKind

HAMMER_COLUMNS = {
    "agents": "Agents", "verdict": "Verdict", "elapsed_s": "Elapsed (s)", "ops_per_s": "Ops/s",
    "commits_landed": "Commits landed", "commits_per_minute": "Commits/min",
    "commit_p50_ms": "Commit p50 (ms)", "commit_p95_ms": "Commit p95 (ms)",
    "commit_p99_ms": "Commit p99 (ms)", "fast_p95_ms": "Fast read p95 (ms)",
    "peak_rss_mb": "Peak server RSS (MB)", "disk_kb_per_commit": "Disk KB/commit",
    "lost_writes": "Lost writes", "invariant_violations": "Invariant violations",
}

_HEADER = re.compile(
    r"sace-hammer run (?P<run_id>\S+) \| mode (?P<mode>\S+) \| (?P<agents>\d+) agents \| "
    r"branch (?P<branch>\S+) \| (?P<elapsed>[\d.]+)s"
)
_ROW = re.compile(r"^\s+(?P<name>[a-z_]+)\s+(?P<value>-?[\d.]+)\s*$")
_LATENCY = re.compile(
    r"^\s+(?P<lane>[a-z_]+)\s+(?P<count>\d+)\s+(?P<p50>[\d.]+)\s+(?P<p95>[\d.]+)\s+"
    r"(?P<p99>[\d.]+)\s+(?P<max>[\d.]+)\s*$"
)


def _number(text: str) -> int | float:
    return float(text) if "." in text else int(text)


def parse_scorecard(text: str) -> dict[str, Any] | None:
    """Parse the human `sace-hammer` scorecard into the `--json` report shape."""
    header = _HEADER.search(text)
    verdict = re.search(r"^VERDICT: (PASS|FAIL)\s*$", text, re.MULTILINE)
    if header is None or verdict is None:
        return None
    sections: dict[str, dict[str, Any]] = {"invariants": {}, "restart": {}, "throughput": {}}
    lanes: dict[str, dict[str, Any]] = {}
    current: str | None = None
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith("invariants"):
            current = "invariants"
        elif stripped.startswith("restart tracking"):
            current = "restart"
        elif stripped.startswith("throughput"):
            current = "throughput"
        elif stripped.startswith("latency (ms)"):
            current = "latency"
        elif stripped.startswith("http status:"):
            current = None
        elif current == "latency" and (match := _LATENCY.match(line)):
            lanes[match["lane"]] = {"count": int(match["count"]), "p50_ms": float(match["p50"]),
                                    "p95_ms": float(match["p95"]), "p99_ms": float(match["p99"]),
                                    "max_ms": float(match["max"])}
        elif current in sections and (match := _ROW.match(line)):
            sections[current][match["name"]] = _number(match["value"])
    statuses = re.search(r"^http status:(.*)$", text, re.MULTILINE)
    http_status = dict(
        (key, int(value)) for key, value in re.findall(r"(\w+)=(\d+)", statuses.group(1))
    ) if statuses else {}
    return {
        "verdict": verdict.group(1), "run_id": header["run_id"], "mode": header["mode"],
        "agents": int(header["agents"]), "branch": header["branch"],
        "elapsed_secs": float(header["elapsed"]), "setup_error": None,
        "invariants": sections["invariants"], "restart": sections["restart"],
        "throughput": sections["throughput"], "latency_ms": lanes, "http_status": http_status,
        "violations": [], "error_samples": [],
    }


def parse_hammer_output(text: str) -> dict[str, Any] | None:
    """The hammer report from `--json` output (one line or pretty-printed), else the scorecard."""
    candidates = [line.strip() for line in reversed(text.splitlines()) if line.strip().startswith("{")]
    start = text.find("{")
    if start >= 0:
        candidates.append(text[start:])
    for candidate in candidates:
        try:
            data = json.loads(candidate)
        except json.JSONDecodeError:
            continue
        if isinstance(data, dict) and "verdict" in data:
            return data
    return parse_scorecard(text)


def _finite(value: object) -> float | None:
    return float(value) if type(value) in (int, float) else None


def summarize_hammer(report: dict[str, Any], *, peak_rss_mb: float | None = None,
                     disk_delta_kb: float | None = None,
                     reachable_commits: int | None = None) -> dict[str, Any]:
    """Condense one hammer report into the benchmark's hammer_results row.

    The commit path is the hammer's compile lane (begin_tx, stage_batch, preview, commit).
    """
    throughput = report.get("throughput") or {}
    latency = report.get("latency_ms") or {}
    invariants = report.get("invariants") or {}
    commit = latency.get("compile") or {}
    fast = latency.get("fast_ast") or {}
    elapsed = _finite(report.get("elapsed_secs"))
    requests = throughput.get("requests")
    landed = throughput.get("commits_landed")
    violations = [value for value in invariants.values() if type(value) is int]
    disk_per_commit = (round(disk_delta_kb / landed, 3)
                       if disk_delta_kb is not None and isinstance(landed, int) and landed > 0 else None)
    lost = (max(0, landed - reachable_commits)
            if isinstance(landed, int) and reachable_commits is not None else None)
    return {
        "agents": report.get("agents"), "verdict": report.get("verdict"),
        "passed": report.get("verdict") == "PASS", "mode": report.get("mode"),
        "run_id": report.get("run_id"), "elapsed_s": elapsed, "requests": requests,
        "ops_per_s": round(requests / elapsed, 3) if isinstance(requests, int) and elapsed else None,
        "commits_attempted": throughput.get("commits_attempted"), "commits_landed": landed,
        "commits_per_minute": _finite(throughput.get("commits_per_minute")),
        "commit_p50_ms": _finite(commit.get("p50_ms")), "commit_p95_ms": _finite(commit.get("p95_ms")),
        "commit_p99_ms": _finite(commit.get("p99_ms")), "fast_p50_ms": _finite(fast.get("p50_ms")),
        "fast_p95_ms": _finite(fast.get("p95_ms")), "peak_rss_mb": peak_rss_mb,
        "disk_kb_per_commit": disk_per_commit, "lost_writes": lost,
        "invariant_violations": sum(violations) if violations else None,
        "setup_error": report.get("setup_error"), "error": None,
    }


def mock_hammer_report(agents: int) -> dict[str, Any]:
    """A deterministic report in the real `sace-hammer --json` shape, scaled by agent count."""
    elapsed = 60.0
    landed = agents * 24
    requests = agents * 180
    return {
        "verdict": "PASS", "run_id": f"mock{agents:04d}", "mode": "mixed", "agents": agents,
        "branch": f"hammer-bench-{agents}a", "elapsed_secs": elapsed, "setup_error": None,
        "invariants": {"tx_aliasing_violations": 0, "poison_commit_accepted": 0,
                       "idempotency_violations": 0, "broken_pipe_errors": 0},
        "restart": {"sessions_initialized": agents, "sessions_survived_restart": 0,
                    "sessions_lost_on_restart": 0, "transport_errors": 0},
        "throughput": {"requests": requests, "fast_ops": agents * 90, "commits_attempted": agents * 30,
                       "commits_landed": landed, "commits_rejected": agents * 6, "conflicts": agents,
                       "poison_attempts": agents * 4, "poison_rejected": agents * 4,
                       "commits_per_minute": landed / (elapsed / 60), "estimated_lines_per_hour": landed * 360.0},
        "latency_ms": {
            "compile": {"count": agents * 120, "p50_ms": 40.0 + agents * 0.5,
                        "p95_ms": 120.0 + agents * 2.0, "p99_ms": 250.0 + agents * 4.0, "max_ms": 900.0},
            "fast_ast": {"count": agents * 90, "p50_ms": 3.0, "p95_ms": 9.0 + agents * 0.1,
                         "p99_ms": 20.0, "max_ms": 60.0},
        },
        "http_status": {"200": requests}, "violations": [], "error_samples": [],
    }


def reachable_hammer_commits(endpoint: Any, branch: str, run_id: str, limit: int) -> int | None:
    """Count this run's non-poison hammer commits reachable from the branch, or None."""
    try:
        envelope = endpoint.call("log_commits", {"ref": branch, "limit": max(1, limit)})
    except (OSError, RuntimeError, ValueError):
        return None
    commits = (envelope.get("result") or {}).get("commits") if envelope.get("ok") else None
    if not isinstance(commits, list):
        return None
    prefix = f"sace-hammer {run_id}: agent "
    return sum(1 for entry in commits
               if isinstance(entry, dict) and str(entry.get("message") or "").startswith(prefix))


def _hammer_fixture(root: Path) -> Path:
    """A tiny Git repo whose `.py` files route to SACE's Python adapter."""
    from .runners import _git

    workspace = root / "hammer-repo"
    (workspace / "hammer").mkdir(parents=True)
    (workspace / "hammer" / "__init__.py").write_text('"""sace-hammer scratch package."""\n', encoding="utf-8")
    (workspace / "README.md").write_text("# sace-hammer benchmark fixture\n", encoding="utf-8")
    _git(["init", "-q", "-b", "main"], workspace)
    _git(["add", "-A"], workspace)
    _git(["commit", "-qm", "Seed sace-hammer fixture"], workspace)
    return workspace


def run_hammer(agents: int, *, mock: bool, hammer_bin: str | None = None,
               server_bin: str | None = None, rust_adapter_bin: str | None = None,
               duration_s: int = 60, mode: str = "mixed", allow_stale: bool = False) -> dict[str, Any]:
    """Run sace-hammer once at one agent count and return its condensed result row."""
    if mock:
        report = mock_hammer_report(agents)
        landed = report["throughput"]["commits_landed"]
        result = summarize_hammer(report, peak_rss_mb=180.0 + agents * 2.5,
                                  disk_delta_kb=landed * 6.5, reachable_commits=landed)
        return {**result, "synthetic": True}

    from .runners import (
        HostSampler, _binary, boot_sace, disk_usage_mb, ensure_fresh_binary,
        run_process, server_source_roots,
    )

    root = Path(__file__).resolve().parents[2]
    binary = _binary("sace-hammer", hammer_bin or os.environ.get("SACE_BENCH_HAMMER_BIN"), (
        root / "target/release/sace-hammer", root / "target/debug/sace-hammer",
    ))
    ensure_fresh_binary(binary, root, source_roots=server_source_roots(root), allow_stale=allow_stale)
    branch = f"hammer-bench-{agents}a"
    with tempfile.TemporaryDirectory(prefix="bench-hammer-") as temporary:
        workspace = _hammer_fixture(Path(temporary))
        with boot_sace(workspace, TrackKind.SACE_SGP, {}, server_bin=server_bin,
                       rust_adapter_bin=rust_adapter_bin, allow_stale=allow_stale) as endpoint:
            data = [endpoint.data_dir] if endpoint.data_dir else []
            before_mb = disk_usage_mb(data)
            sampler = HostSampler(worktree_paths=data, interval_s=0.25,
                                  **({"root_pid": endpoint.pid} if endpoint.pid else {}))
            command = [binary, "--url", endpoint.url, "--repo", "benchmark", "--agents", str(agents),
                       "--duration-secs", str(duration_s), "--branch", branch, "--create-branch",
                       "--base-ref", endpoint.ref, "--mode", mode, "--json"]
            # The token travels in the environment, never on the command line.
            env = dict(os.environ, SACE_TOKEN=endpoint.token)
            with sampler:
                process = run_process(command, workspace, duration_s + 900, env)
            report = parse_hammer_output(process.stdout)
            if report is None:
                return {"agents": agents, "verdict": None, "passed": False,
                        "error": f"sace-hammer produced no report (exit {process.exit_code}): "
                                 f"{process.stderr[-2000:]}"}
            landed = (report.get("throughput") or {}).get("commits_landed")
            reachable = reachable_hammer_commits(
                endpoint, branch, str(report.get("run_id")),
                (landed if isinstance(landed, int) else 0) + 64,
            )
            after_mb = disk_usage_mb(data)
            return summarize_hammer(report, peak_rss_mb=sampler.summary().get("peak_rss_mb"),
                                    disk_delta_kb=(after_mb - before_mb) * 1024,
                                    reachable_commits=reachable)


def run_hammer_suite(agent_counts: Sequence[int], *, mock: bool, hammer_bin: str | None = None,
                     server_bin: str | None = None, rust_adapter_bin: str | None = None,
                     duration_s: int = 60, mode: str = "mixed",
                     allow_stale: bool = False) -> list[dict[str, Any]]:
    """Run sace-hammer at each agent count. Live failures become error rows, not crashes."""
    results = []
    for agents in agent_counts:
        try:
            results.append(run_hammer(agents, mock=mock, hammer_bin=hammer_bin, server_bin=server_bin,
                                      rust_adapter_bin=rust_adapter_bin, duration_s=duration_s,
                                      mode=mode, allow_stale=allow_stale))
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
            if mock:
                raise
            results.append({"agents": agents, "verdict": None, "passed": False, "error": str(exc)})
    return results
