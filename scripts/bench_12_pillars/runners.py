"""Client, process, and track runners for the real-project benchmark."""

from __future__ import annotations

import concurrent.futures
import contextlib
import hashlib
import json
import os
import shutil
import shlex
import signal
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request
import uuid
from collections import Counter
from pathlib import Path
from typing import Any

from collections.abc import Iterable, Iterator, Sequence
import http.client
import platform
import re
from dataclasses import dataclass, field, replace
from .models import ClientKind, PillarId, PillarMetrics, RepoKind, RunMetadata, TrackKind
from .sgp_client import SgpClient
from .freshness import ensure_fresh_binary, find_binary as _binary, rust_adapter_source_roots, server_source_roots

@dataclass
class ProcessResult:
    exit_code: int
    stdout_lines: list[str]
    stderr: str
    wall_s: float
    timed_out: bool = False

    @property
    def stdout(self) -> str:
        return "\n".join(self.stdout_lines)

def run_process(
    command: Sequence[str], cwd: Path, timeout_s: float = 900,
    env: dict[str, str] | None = None,
) -> ProcessResult:
    start = time.monotonic()
    linux_group = os.name == "posix"
    with subprocess.Popen(
        command, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, text=True, errors="replace", start_new_session=linux_group,
    ) as proc:
        timed_out = False
        try:
            stdout, stderr = proc.communicate(timeout=timeout_s)
        except subprocess.TimeoutExpired:
            timed_out = True
            with contextlib.suppress(ProcessLookupError):
                if linux_group:
                    os.killpg(proc.pid, signal.SIGKILL)
                else:
                    proc.kill()
            stdout, stderr = proc.communicate()
    return ProcessResult(proc.returncode, stdout.splitlines(), stderr, time.monotonic() - start, timed_out)

@dataclass(frozen=True)
class SaceEndpoint:
    url: str
    token: str = field(repr=False)
    ref: str = "main"
    data_dir: Path | None = None
    import_s: float | None = None
    import_peak_rss_mb: float | None = None
    pid: int | None = None
    adapter_idle_secs: int | None = None
    metrics_path: Path | None = None
    stats_bin: str | None = None
    server_bin: str | None = None
    _local: threading.local = field(default_factory=threading.local, init=False, compare=False, repr=False)

    def call(self, operation: str, arguments: dict[str, Any]) -> dict[str, Any]:
        # @sace-calls SgpClient.call
        client = getattr(self._local, "client", None)
        if client is None:
            client = SgpClient(self.url, self.token, ref=self.ref)
            self._local.client = client
        return client.call(operation, arguments)

@dataclass
class AgentResult:
    ok: bool
    text: str
    metrics: PillarMetrics = field(default_factory=PillarMetrics)
    tool_counts: dict[str, int] = field(default_factory=dict)

    def observation(self) -> dict[str, Any]:
        text = self.text.strip()
        if text.startswith("```") and text.endswith("```"):
            _, _, text = text.partition("\n")
            text = text[:-3].strip()
        observation = json.loads(text)
        if not isinstance(observation, dict):
            raise ValueError("agent observation must be a JSON object")
        return observation

def _json_events(lines: Iterable[str]) -> Iterator[dict[str, Any]]:
    for line in lines:
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(event, dict):
            yield event

def _claude_result(proc: ProcessResult) -> AgentResult:
    counts: Counter[str] = Counter()
    usage: Counter[str] = Counter()
    usage_keys = ("input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
    errors: set[str] = set()
    assistants: set[str] = set()
    tool_ids: set[str] = set()
    first_attempts: dict[tuple[str, str], str] = {}
    result = None
    for event in _json_events(proc.stdout_lines):
        message = event.get("message") or {}
        kind = event.get("type")
        if kind == "assistant":
            identity = message.get("id", f"anonymous-{len(assistants)}")
            if identity not in assistants:
                assistants.add(identity)
                usage.update({key: int(message.get("usage", {}).get(key, 0)) for key in usage_keys})
            for block in message.get("content", []):
                if block.get("type") == "tool_use" and block.get("id") not in tool_ids:
                    tool_ids.add(block["id"])
                    name = block["name"]
                    counts[name] += 1
                    signature = (name, json.dumps(block.get("input"), sort_keys=True))
                    first_attempts.setdefault(signature, block["id"])
        elif kind == "user":
            for block in message.get("content", []):
                if block.get("type") == "tool_result" and block.get("is_error"):
                    errors.add(block["tool_use_id"])
        elif kind == "result":
            result = event
    final = result or {}
    if isinstance(final.get("usage"), dict):
        usage = Counter({key: int(final["usage"].get(key, 0)) for key in usage_keys})
    calls = sum(counts.values())
    metrics = PillarMetrics(
        wall_s=proc.wall_s, turns=final.get("num_turns", len(assistants)),
        cost_usd=final.get("total_cost_usd"), total_tokens=sum(usage.values()) if usage else None,
        cache_read_tokens=usage["cache_read_input_tokens"] if usage else None,
        cache_write_tokens=usage["cache_creation_input_tokens"] if usage else None,
        tool_search_calls=counts["ToolSearch"], tool_calls=calls, tool_errors=len(errors),
        first_try_valid_call_rate=(
            sum(identity not in errors for identity in first_attempts.values()) / len(first_attempts)
            if first_attempts else None
        ),
    )
    ok = not proc.timed_out and proc.exit_code == 0 and final.get("subtype") == "success" and not final.get("is_error")
    return AgentResult(ok, str(final.get("result", "")), metrics, dict(counts))

def _codex_result(proc: ProcessResult, rates: tuple[float, float, float] | None = None) -> AgentResult:
    counts: Counter[str] = Counter()
    usage: Counter[str] = Counter()
    turns = failed = errors = 0
    text = ""
    seen: set[str] = set()
    first_attempts: dict[tuple[str, str], bool] = {}
    for event in _json_events(proc.stdout_lines):
        kind = event.get("type")
        item = event.get("item") or {}
        item_type = item.get("type")
        if kind in {"item.completed", "item.updated"} and item_type == "agent_message":
            text = item.get("text", text)
        if kind == "item.completed" and item.get("id") not in seen:
            if item_type in {"command_execution", "file_change", "web_search", "tool_search"}:
                seen.add(item["id"])
                name = item.get("tool") or item_type
                counts[name] += 1
                failed_call = item.get("status") == "failed" or bool(item.get("error") or item.get("exit_code"))
                errors += int(failed_call)
                arguments = [item.get(key) for key in ("server", "arguments", "command", "changes", "query")]
                # Some item types expose no call input. Keep those invocations distinct.
                signature = json.dumps(arguments, sort_keys=True) if any(arguments) else item["id"]
                first_attempts.setdefault((name, signature), not failed_call)
        if kind == "turn.completed":
            turns += 1
            usage.update(event.get("usage") or {})
        elif kind == "turn.failed":
            failed += 1
    calls = sum(counts.values())
    cost = None
    if rates is not None and usage:
        cached = min(usage["input_tokens"], usage["cached_input_tokens"])
        cost = ((usage["input_tokens"] - cached) * rates[0] + cached * rates[1]
                + usage["output_tokens"] * rates[2]) / 1_000_000
    metrics = PillarMetrics(
        wall_s=proc.wall_s, turns=turns + failed, cost_usd=cost,
        notes=["Codex cost estimated from supplied token rates."] if cost is not None else [],
        total_tokens=usage["input_tokens"] + usage["output_tokens"] if usage else None,
        cache_read_tokens=usage["cached_input_tokens"] if usage else None,
        tool_search_calls=counts["tool_search"] + counts["ToolSearch"],
        tool_calls=calls, tool_errors=errors,
        first_try_valid_call_rate=sum(first_attempts.values()) / len(first_attempts) if first_attempts else None,
    )
    return AgentResult(not proc.timed_out and proc.exit_code == 0 and turns > 0 and not failed,
                       text, metrics, dict(counts))

@dataclass(frozen=True)
class ClientRunner:
    kind: ClientKind
    executable: str | None = None
    model: str | None = None
    codex_rates: tuple[float, float, float] | None = None
    zero_instructions: bool = False

    def run(self, prompt: str, cwd: Path, *, env: dict[str, str] | None = None,
            sgp: SaceEndpoint | None = None, timeout_s: float = 900) -> AgentResult:
        if self.kind is ClientKind.MOCK:
            seed = hashlib.sha256(prompt.encode()).digest()
            metrics = PillarMetrics(
                wall_s=(seed[0] + 1) / 1000, cost_usd=0, total_tokens=300 + seed[1],
                cache_read_tokens=seed[2], cache_write_tokens=0, turns=2,
                tool_calls=3, tool_errors=0, tool_search_calls=1, first_try_valid_call_rate=1,
            )
            return AgentResult(True, "{}", metrics, {"ToolSearch": 1})
        proc_env = dict(os.environ) if env is None else dict(env)
        if self.kind not in (ClientKind.CLAUDE, ClientKind.CODEX):
            raise ValueError(f"{self.kind.value} must be driven by the scenario")
        invoke = self._claude if self.kind is ClientKind.CLAUDE else self._codex
        # @sace-calls _isolate_client_config
        # @sace-calls _configure_sgp
        with tempfile.TemporaryDirectory(prefix="bench-client-") as temporary:
            root = Path(temporary)
            _isolate_client_config(self.kind, proc_env, root)
            if sgp is not None:
                sandbox = root / "client"
                sandbox.mkdir()
                _configure_sgp(sgp, sandbox, proc_env)
                cwd = sandbox
            return invoke(prompt, cwd, proc_env, sgp is not None, timeout_s)

    def _claude(self, prompt: str, cwd: Path, env: dict[str, str], use_sgp: bool,
                timeout_s: float) -> AgentResult:
        cmd = [self.executable or "claude", "-p", "--model", self.model or "claude-opus-5-5",
               "--output-format", "stream-json", "--verbose", "--no-session-persistence"]
        if use_sgp:
            if self.zero_instructions:
                cmd.append("--bare")
            cmd += ["--permission-mode", "dontAsk", "--allowedTools", "Bash(sgp *)", "--disallowedTools",
                    "Read,Edit,MultiEdit,Write,Grep,Glob,LS,NotebookEdit,WebFetch,WebSearch,Task,Agent"]
        else:
            cmd += ["--allowedTools", "Bash,Read,Edit,MultiEdit,Write,Grep,Glob"]
        return _claude_result(run_process([*cmd, "--", prompt], cwd, timeout_s, env))

    def _codex(self, prompt: str, cwd: Path, env: dict[str, str], use_sgp: bool,
               timeout_s: float) -> AgentResult:
        cmd = [self.executable or "codex", "-a", "never"]
        if use_sgp:
            cmd += ["-c", "sandbox_workspace_write.network_access=true",
                    "-c", "sandbox_workspace_write.exclude_tmpdir_env_var=true",
                    "-c", "sandbox_workspace_write.exclude_slash_tmp=true"]
            if self.zero_instructions:
                cmd += ["-c", "project_doc_max_bytes=0"]
        cmd += ["exec", "--model", self.model or "gpt-6.2-sol", "--json",
                "--sandbox", "workspace-write", "--skip-git-repo-check", "--ephemeral"]
        if not use_sgp:
            for key in ("CARGO_HOME", "CARGO_TARGET_DIR"):
                if location := env.get(key):
                    cmd += ["--add-dir", location]
        cmd += ["--", prompt]
        return _codex_result(run_process(cmd, cwd, timeout_s, env), self.codex_rates)

def _isolate_client_config(kind: ClientKind, env: dict[str, str], root: Path) -> None:
    if kind is ClientKind.CODEX:
        setting, directory, credential = "CODEX_HOME", ".codex", "auth.json"
    else:
        setting, directory, credential = "CLAUDE_CONFIG_DIR", ".claude", ".credentials.json"
    current = Path(env.get(setting) or Path.home() / directory)
    isolated = root / directory
    isolated.mkdir(mode=0o700)
    if (auth := current / credential).is_file():
        shutil.copy2(auth, isolated / credential)
    env[setting] = str(isolated)

def _configure_sgp(endpoint: SaceEndpoint, sandbox: Path, env: dict[str, str]) -> None:
    candidates = (Path(endpoint.server_bin).with_name("sgp"),) if endpoint.server_bin else ()
    binary = _binary("sgp", env.get("SACE_BENCH_SGP_BIN"), candidates)
    bin_dir = sandbox / "bin"
    bin_dir.mkdir()
    shim = bin_dir / "sgp"
    shim.write_text(
        '#!/bin/sh\n'
        f'exec {shlex.quote(binary)} --server "$BENCH_SGP_URL" --ref "$BENCH_SGP_REF" "$@"\n',
        encoding="utf-8",
    )
    shim.chmod(0o700)
    session = f"bench-{uuid.uuid4().hex}"
    agent = mint_agent_endpoint(endpoint, agent=session) if endpoint.server_bin else endpoint
    env.update(
        PATH=os.pathsep.join((str(bin_dir), env.get("PATH", os.defpath))),
        SACE_HOME=str(sandbox / "sace"),
        SACE_TOKEN=agent.token,
        SACE_SGP_SESSION=session,
        BENCH_SGP_URL=endpoint.url,
        BENCH_SGP_REF=endpoint.ref,
    )

@dataclass
class RunContext:
    pillar: PillarId
    repo: RepoKind
    track: TrackKind
    client: ClientKind
    agents: int
    runner: ClientRunner
    workspace: Path | None = None
    env: dict[str, str] = field(default_factory=dict)
    sgp: SaceEndpoint | None = None
    scope: str = "standard"
    agent_cwd: Path | None = None
    repeat: int = 1
    artifact_dir: Path | None = None



MB = 1024 * 1024



def percentile(values: Sequence[float], fraction: float) -> float | None:
    """Nearest-rank percentile; None for an empty series."""
    if not values:
        return None
    ordered = sorted(values)
    rank = max(1, -(-len(ordered) * fraction // 1))
    return ordered[min(len(ordered), int(rank)) - 1]



def disk_usage_mb(paths: Iterable[str | Path]) -> float:
    """Apparent bytes under paths, counting hard links once and never following symlinks."""
    size = 0
    seen: set[tuple[int, int]] = set()
    for root in paths:
        for directory, _, files in os.walk(root):
            for name in files:
                with contextlib.suppress(OSError):
                    info = (Path(directory) / name).lstat()
                    key = (info.st_dev, info.st_ino)
                    if key not in seen:
                        seen.add(key)
                        size += info.st_size
    return size / MB



def parse_psi(text: str) -> dict[str, int]:
    """Map PSI lines (some/full) to their cumulative stall microseconds."""
    totals: dict[str, int] = {}
    for line in text.splitlines():
        kind, *pairs = line.split()
        for pair in pairs:
            key, _, value = pair.partition("=")
            if key == "total" and value.isdecimal():
                totals[kind] = int(value)
    return totals



def parse_proc_io(text: str) -> tuple[int, int] | None:
    """Return storage-layer (read_bytes, write_bytes) from /proc/<pid>/io."""
    values = {}
    for line in text.splitlines():
        key, _, value = line.partition(":")
        if value.strip().isdecimal():
            values[key.strip()] = int(value)
    if "read_bytes" not in values or "write_bytes" not in values:
        return None
    return values["read_bytes"], values["write_bytes"]



def parse_meminfo_swap_kb(text: str) -> int | None:
    values = {}
    for line in text.splitlines():
        key, _, rest = line.partition(":")
        fields_ = rest.split()
        if fields_ and fields_[0].isdecimal():
            values[key] = int(fields_[0])
    if "SwapTotal" not in values or "SwapFree" not in values:
        return None
    return values["SwapTotal"] - values["SwapFree"]



def parse_vmstat_oom(text: str) -> int | None:
    for line in text.splitlines():
        key, _, value = line.partition(" ")
        if key == "oom_kill" and value.strip().isdecimal():
            return int(value)
    return None



def parse_ps(text: str) -> dict[int, tuple[int, float, float]]:
    """Parse `ps -A -o pid=,ppid=,rss=,%cpu=` into pid -> (ppid, rss_kb, cpu_pct)."""
    table: dict[int, tuple[int, float, float]] = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) < 4:
            continue
        with contextlib.suppress(ValueError):
            table[int(parts[0])] = (int(parts[1]), float(parts[2]), float(parts[3].replace(",", ".")))
    return table



def _descendants(root: int, parents: dict[int, int]) -> set[int]:
    children: dict[int, list[int]] = {}
    for pid, parent in parents.items():
        children.setdefault(parent, []).append(pid)
    tree, stack = set(), [root]
    while stack:
        pid = stack.pop()
        if pid in tree:
            continue
        tree.add(pid)
        stack.extend(children.get(pid, ()))
    return tree



def _read(path: Path) -> str | None:
    try:
        return path.read_text()
    except OSError:
        return None



@dataclass
class HostSampler:
    """Measure the trial process tree, host pressure, and workspace bytes.

    Linux reads /proc (per-tree RSS/CPU/IO, PSI, vmstat, meminfo). Other POSIX
    hosts fall back to `ps` for RSS, CPU, and process counts. Disk usage of
    worktree_paths is measured everywhere: the first sample is the baseline,
    and record_retained() measures what survives teardown.

    The measured tree is every descendant of root_pid. root_pid itself is
    included only when it is not the Python benchmark harness (e.g. a server PID),
    unless include_root says otherwise, so the harness's own RSS, CPU, and IO never
    count toward a trial. RSS and CPU are None when no trial process was observed.

    Disk IO tracks each process (pid, start time) by the high-water mark of its
    /proc/<pid>/io counters. Those counters are cumulative: they absorb the IO of
    every child the process reaps. So when a tracked process disappears, its IO is
    credited to its nearest live ancestor in the tree (which reaped it and now
    reports it), or banked once if it left the tree, e.g. reaped by the harness.
    A grandchild's write is therefore counted exactly once, never again in its
    parent and the harness, while short-lived children reaped by a sampled
    process (rustc under cargo) are still counted. Only a top-level process that
    starts and exits entirely between two samples goes unobserved.
    """

    worktree_paths: Sequence[str | Path] = ()
    interval_s: float = 0.5
    proc_root: Path = Path("/proc")
    root_pid: int = field(default_factory=os.getpid)
    include_root: bool | None = None
    _cancel: threading.Event = field(default_factory=threading.Event, init=False)
    _thread: threading.Thread | None = field(default=None, init=False)
    _lock: threading.Lock = field(default_factory=threading.Lock, init=False)
    _rss: list[float] = field(default_factory=list, init=False)
    _cpu: list[float] = field(default_factory=list, init=False)
    _processes: int | None = field(default=None, init=False)
    _load: float | None = field(default=None, init=False)
    _disk: float | None = field(default=None, init=False)
    _baseline_disk: float | None = field(default=None, init=False)
    _retained: float | None = field(default=None, init=False)
    _previous: dict[tuple[int, int], int] = field(default_factory=dict, init=False)
    _previous_at: float | None = field(default=None, init=False)
    # Per-process (pid, start time) IO baselines, high-water marks, and tree parents.
    _io_start: dict[tuple[int, int], tuple[int, int]] = field(default_factory=dict, init=False)
    _io_last: dict[tuple[int, int], tuple[int, int]] = field(default_factory=dict, init=False)
    _io_parent: dict[tuple[int, int], tuple[int, int] | None] = field(default_factory=dict, init=False)
    _io_retired: list[int] = field(default_factory=lambda: [0, 0], init=False)
    _io_seen: bool = field(default=False, init=False)
    _host_start: dict[str, int] = field(default_factory=dict, init=False)
    _host_end: dict[str, int] = field(default_factory=dict, init=False)
    _swap_start: int | None = field(default=None, init=False)
    _swap_peak: int | None = field(default=None, init=False)
    _first: bool = field(default=True, init=False)

    def __enter__(self) -> HostSampler:
        self._host_start = self._host_counters()
        self._sample()
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, *exc: object) -> None:
        self._cancel.set()
        if self._thread is not None:
            self._thread.join()
        self._sample()
        self._host_end = self._host_counters()

    def _loop(self) -> None:
        while not self._cancel.wait(self.interval_s):
            self._sample()

    def _linux(self) -> bool:
        return (self.proc_root / "self" / "stat").is_file() or (self.proc_root / str(self.root_pid)).is_dir()

    def _host_counters(self) -> dict[str, int]:
        """Cumulative host-wide counters: PSI stall totals (us) and OOM kills."""
        counters: dict[str, int] = {}
        if not self._linux():
            return counters
        for resource in ("cpu", "memory", "io"):
            if (text := _read(self.proc_root / "pressure" / resource)) is not None:
                for kind, total in parse_psi(text).items():
                    counters[f"{resource}_{kind}"] = total
        if (text := _read(self.proc_root / "vmstat")) is not None and (oom := parse_vmstat_oom(text)) is not None:
            counters["oom_kill"] = oom
        return counters

    def _sample(self) -> None:
        with self._lock:
            disk = disk_usage_mb(self.worktree_paths)
            if self._baseline_disk is None:
                self._baseline_disk = disk
            self._disk = max(self._disk or 0.0, disk)
            with contextlib.suppress(OSError, AttributeError):
                load = os.getloadavg()[0]
                self._load = max(self._load or 0.0, load)
            if self._linux():
                self._sample_proc()
            elif os.name == "posix":
                self._sample_ps()
            self._first = False

    def _sample_proc(self) -> None:
        proc = self.proc_root
        parents: dict[int, int] = {}
        stats: dict[int, tuple[int, int, int]] = {}
        for path in proc.iterdir():
            if not path.name.isdecimal():
                continue
            with contextlib.suppress(OSError, ValueError, IndexError):
                tail = (path / "stat").read_text().rsplit(")", 1)[1].split()
                pid = int(path.name)
                parents[pid] = int(tail[1])
                # utime+stime, start time (identity across PID reuse), RSS pages.
                stats[pid] = (int(tail[11]) + int(tail[12]), int(tail[19]), max(0, int(tail[21])))
        tree = self._tree(parents) & stats.keys()
        page = os.sysconf("SC_PAGE_SIZE") if hasattr(os, "sysconf") else 4096
        rss_pages = 0
        ticks: dict[tuple[int, int], int] = {}
        current: dict[tuple[int, int], tuple[int, int]] = {}
        tree_parents: dict[tuple[int, int], tuple[int, int] | None] = {}
        for pid in tree:
            tick, started, pages = stats[pid]
            ticks[(pid, started)] = tick
            rss_pages += pages
            if (text := _read(proc / str(pid) / "io")) is not None and (io := parse_proc_io(text)) is not None:
                parent = parents[pid]
                current[(pid, started)] = io
                tree_parents[(pid, started)] = (parent, stats[parent][1]) if parent in tree else None
        self._record_io(current, tree_parents)
        self._rss.append(rss_pages * page / MB)
        self._processes = max(self._processes or 0, len(tree))
        now = time.monotonic()
        if self._previous_at is not None and now > self._previous_at:
            elapsed = now - self._previous_at
            delta = sum(max(0, tick - self._previous.get(key, 0)) for key, tick in ticks.items())
            hertz = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100
            self._cpu.append(100 * delta / hertz / elapsed)
        self._previous, self._previous_at = ticks, now
        if (text := _read(proc / "meminfo")) is not None and (swap := parse_meminfo_swap_kb(text)) is not None:
            if self._swap_start is None:
                self._swap_start = swap
            self._swap_peak = max(self._swap_peak or swap, swap)

    def _tree(self, parents: dict[int, int]) -> set[int]:
        """The measured trial tree: root_pid's descendants, without root_pid by default."""
        tree = _descendants(self.root_pid, parents)
        include = self.root_pid != os.getpid() if self.include_root is None else self.include_root
        if not include:
            tree.discard(self.root_pid)
        return tree

    def _record_io(self, current: dict[tuple[int, int], tuple[int, int]],
                   parents: dict[tuple[int, int], tuple[int, int] | None]) -> None:
        """Fold one sample of cumulative per-process IO into exactly-once tree totals."""
        if current:
            self._io_seen = True
        for key in [key for key in self._io_last if key not in current]:
            # The process exited and was reaped: its counters now live in the reaper.
            ancestor = self._io_parent.get(key)
            while ancestor is not None and ancestor not in current:
                ancestor = self._io_parent.get(ancestor)
            last, start = self._io_last.pop(key), self._io_start.pop(key, (0, 0))
            if ancestor is not None:
                # A live tracked ancestor reports this IO now; carry the baseline over.
                base = self._io_start.get(ancestor, (0, 0))
                self._io_start[ancestor] = (base[0] + start[0], base[1] + start[1])
            else:
                self._io_retired[0] += max(0, last[0] - start[0])
                self._io_retired[1] += max(0, last[1] - start[1])
        for key, io in current.items():
            if self._first:
                self._io_start.setdefault(key, io)
            last = self._io_last.get(key, (0, 0))
            self._io_last[key] = (max(io[0], last[0]), max(io[1], last[1]))
        # Keep departed ancestors' links so a later exit can still walk past them.
        self._io_parent.update(parents)

    def _sample_ps(self) -> None:
        try:
            listing = subprocess.run(
                ["ps", "-A", "-o", "pid=,ppid=,rss=,%cpu="], capture_output=True, text=True,
                timeout=10, check=False,
            )
        except (OSError, subprocess.SubprocessError):
            return
        if listing.returncode:
            return
        table = parse_ps(listing.stdout)
        tree = self._tree({pid: row[0] for pid, row in table.items()}) & table.keys()
        self._rss.append(sum(table[pid][1] for pid in tree) / 1024)
        self._cpu.append(sum(table[pid][2] for pid in tree))
        self._processes = max(self._processes or 0, len(tree))

    def record_retained(self) -> float | None:
        """Measure bytes left behind after teardown, relative to the baseline."""
        if self._baseline_disk is None:
            return None
        self._retained = max(0.0, disk_usage_mb(self.worktree_paths) - self._baseline_disk)
        return self._retained

    def _host_delta(self, key: str) -> int | None:
        if key not in self._host_start or key not in self._host_end:
            return None
        return max(0, self._host_end[key] - self._host_start[key])

    def summary(self) -> dict[str, float | int | None]:
        def psi_ms(key: str) -> float | None:
            delta = self._host_delta(key)
            return None if delta is None else delta / 1000

        io = None
        if self._io_seen:
            reads, writes = self._io_retired
            for key, (read, write) in self._io_last.items():
                first_read, first_write = self._io_start.get(key, (0, 0))
                reads += max(0, read - first_read)
                writes += max(0, write - first_write)
            io = (reads / MB, writes / MB)
        swap = None
        if self._swap_start is not None and self._swap_peak is not None:
            swap = (self._swap_peak - self._swap_start) / 1024
        has_disk = bool(self.worktree_paths)
        # A tree that never had a live process at a sample has no measured RSS or CPU.
        rss = self._rss if self._processes else []
        cpu = self._cpu if self._processes else []
        return {
            "peak_rss_mb": max(rss) if rss else None,
            "p95_rss_mb": percentile(rss, 0.95),
            "peak_cpu_pct": max(cpu) if cpu else None,
            "p95_cpu_pct": percentile(cpu, 0.95),
            "peak_processes": self._processes,
            "load_avg_1m_peak": self._load,
            "swap_delta_mb": swap,
            "oom_kills": self._host_delta("oom_kill"),
            "psi_cpu_some_ms": psi_ms("cpu_some"),
            "psi_mem_some_ms": psi_ms("memory_some"),
            "psi_mem_full_ms": psi_ms("memory_full"),
            "psi_io_some_ms": psi_ms("io_some"),
            "disk_read_mb": io[0] if io else None,
            "disk_write_mb": io[1] if io else None,
            "peak_disk_mb": self._disk if self._disk is not None else 0.0,
            "baseline_repo_mb": self._baseline_disk if has_disk else None,
            "peak_disk_delta_mb": (
                max(0.0, self._disk - self._baseline_disk)
                if has_disk and self._disk is not None and self._baseline_disk is not None else None
            ),
            "retained_disk_mb": self._retained,
        }



def _first_line(command: Sequence[str], cwd: Path | None = None) -> str | None:
    try:
        result = subprocess.run(command, cwd=cwd, capture_output=True, text=True, timeout=10, check=False)
    except (OSError, subprocess.SubprocessError):
        return None
    lines = result.stdout.strip().splitlines()
    return lines[0].strip() if result.returncode == 0 and lines else None



def cpu_model(proc_root: Path = Path("/proc")) -> str | None:
    text = _read(proc_root / "cpuinfo")
    if text:
        for line in text.splitlines():
            key, _, value = line.partition(":")
            if key.strip() in ("model name", "Hardware", "Processor") and value.strip():
                return value.strip()
    if platform.system() == "Darwin":
        return _first_line(["sysctl", "-n", "machdep.cpu.brand_string"])
    return platform.processor() or None



def ram_gb() -> float | None:
    with contextlib.suppress(AttributeError, OSError, ValueError):
        return round(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES") / 1024 ** 3, 1)
    if platform.system() == "Darwin" and (raw := _first_line(["sysctl", "-n", "hw.memsize"])):
        with contextlib.suppress(ValueError):
            return round(int(raw) / 1024 ** 3, 1)
    return None



IMDS_BASE = "http://169.254.169.254/latest"



_INSTANCE_TYPE = re.compile(r"[a-z][a-z0-9-]*\.[a-z0-9]+")



_NO_PROXY_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))





def ec2_instance_type(timeout_s: float = 0.3, opener: Any = None) -> str | None:
    """The EC2 instance type via IMDSv2, or None off AWS.

    Each request has a strict timeout and bypasses proxies, so non-AWS hosts never
    hang. BENCH_INSTANCE_TYPE overrides the probe (useful where IMDS is disabled).
    """
    if override := os.environ.get("BENCH_INSTANCE_TYPE", "").strip():
        return override
    open_url = opener or _NO_PROXY_OPENER.open
    try:
        token_request = urllib.request.Request(
            f"{IMDS_BASE}/api/token", method="PUT",
            headers={"X-aws-ec2-metadata-token-ttl-seconds": "60"},
        )
        with open_url(token_request, timeout=timeout_s) as response:
            token = response.read().decode("ascii", errors="replace").strip()
        request = urllib.request.Request(f"{IMDS_BASE}/meta-data/instance-type",
                                         headers={"X-aws-ec2-metadata-token": token})
        with open_url(request, timeout=timeout_s) as response:
            value = response.read().decode("ascii", errors="replace").strip()
    except (OSError, ValueError, http.client.HTTPException):
        return None
    return value if _INSTANCE_TYPE.fullmatch(value) else None





def client_version(binary: str | None, default: str) -> str | None:
    """`<client> --version`, or None when the CLI is not installed."""
    executable = shutil.which(binary or default)
    return _first_line([executable, "--version"]) if executable else None





def collect_run_metadata(hardware_profile: str | None, repeats: int,
                         track_order: Sequence[Sequence[str]], *, claude_bin: str | None = None,
                         codex_bin: str | None = None, claude_model: str | None = None,
                         codex_model: str | None = None, mock: bool = False,
                         preset: str | None = None) -> RunMetadata:
    """Record the host, toolchains, clients, and pinned revisions behind a report.

    Mock runs never invoke the agent CLIs, so their versions stay None.
    """
    from .repos import REPOS

    root = Path(__file__).resolve().parents[2]
    return RunMetadata(
        hostname=socket.gethostname() or None, os=platform.system() or None,
        kernel=platform.release() or None, cpu_model=cpu_model(), vcpus=os.cpu_count(),
        ram_gb=ram_gb(), hardware_profile=hardware_profile, instance_type=ec2_instance_type(),
        sace_sha=_first_line(["git", "rev-parse", "HEAD"], root),
        axum_sha=REPOS[RepoKind.AXUM].revision, hono_sha=REPOS[RepoKind.HONO].revision,
        rustc_version=_first_line(["rustc", "--version"]), node_version=_first_line(["node", "--version"]),
        claude_version=None if mock else client_version(claude_bin, "claude"),
        codex_version=None if mock else client_version(codex_bin, "codex"),
        claude_model=claude_model, codex_model=codex_model, preset=preset,
        repeats=repeats, track_order=[list(order) for order in track_order],
    )

def cpu_seconds() -> float | None:
    try:
        import resource
    except ImportError:
        return None
    return sum(
        usage.ru_utime + usage.ru_stime
        for usage in (resource.getrusage(resource.RUSAGE_SELF), resource.getrusage(resource.RUSAGE_CHILDREN))
    )

def _git(args: Sequence[str], cwd: Path, *, check: bool = True) -> ProcessResult:
    cmd = ["git", "-c", "user.name=SACE Benchmark", "-c", "user.email=benchmark@example.invalid",
           "-c", "commit.gpgsign=false", "-c", f"core.hooksPath={os.devnull}", *args]
    result = run_process(cmd, cwd, 120)
    if check and result.exit_code:
        raise RuntimeError(f"git {args[0]} failed in {cwd}: {result.stderr.strip()}")
    return result

def _sum_metric(sessions: Sequence[AgentResult], name: str) -> int | float | None:
    values = [getattr(session.metrics, name) for session in sessions]
    if any(value is None for value in values):
        return None
    return sum(values)



def check_commands(check: Sequence[str] | Sequence[Sequence[str]]) -> list[tuple[str, ...]]:
    """Normalize one command or a list of commands into a list of commands."""
    if not check:
        return []
    if isinstance(check[0], str):
        return [tuple(check)]  # type: ignore[arg-type]
    return [tuple(command) for command in check]



def link_node_modules(repo: Path, path: Path) -> None:
    """Share the fixture's installed packages with a worktree, as worker_worktrees does.

    A `node_modules/` ignore rule does not match a symlink, so exclude the link in
    the shared info/exclude to keep `git add -A` from committing it.
    """
    if not (repo / "node_modules").is_dir() or (path / "node_modules").exists():
        return
    common = Path(_git(["rev-parse", "--git-common-dir"], repo).stdout.strip())
    exclude = (common if common.is_absolute() else repo / common) / "info" / "exclude"
    existing = exclude.read_text(encoding="utf-8") if exclude.is_file() else ""
    if "/node_modules\n" not in existing.splitlines(keepends=True):
        exclude.parent.mkdir(parents=True, exist_ok=True)
        exclude.write_text(existing + ("" if existing.endswith("\n") or not existing else "\n")
                           + "/node_modules\n", encoding="utf-8")
    (path / "node_modules").symlink_to(repo / "node_modules", target_is_directory=True)

def run_worktree(context: RunContext, prompts: Sequence[str],
                 check: Sequence[str] | Sequence[Sequence[str]]) -> PillarMetrics:
    """Run isolated Git worktrees of a temporary fixture and test the integrated branch.

    check is one command or a list of commands; every command must pass.
    """
    commands = check_commands(check)
    if context.workspace is None or context.track not in (TrackKind.WORKTREE, TrackKind.WORKTREE_SHARED_TARGET):
        raise ValueError("worktree coordination requires a prepared worktree-track workspace")
    if context.runner.kind is ClientKind.MOCK or not prompts or not commands:
        raise ValueError("worktree coordination requires live sessions, prompts, and a check command")
    repo = context.workspace.resolve()
    base = _git(["rev-parse", "HEAD"], repo).stdout
    env = dict(os.environ, **context.env)
    env.pop("CARGO_TARGET_DIR", None)
    for role in ("AUTHOR", "COMMITTER"):
        env[f"GIT_{role}_NAME"] = "SACE Benchmark"
        env[f"GIT_{role}_EMAIL"] = "benchmark@example.invalid"
    start, cpu_before = time.monotonic(), cpu_seconds()
    sessions: list[AgentResult] = []
    resolvers: list[AgentResult] = []
    conflicts = landed = 0
    notes: list[str] = []
    phases: dict[str, float] = {}
    with tempfile.TemporaryDirectory(prefix="agents-", dir=repo.parent) as temporary:
        root = Path(temporary)
        if context.track is TrackKind.WORKTREE_SHARED_TARGET:
            target = root / "target"
            target.mkdir()
            env["CARGO_TARGET_DIR"] = str(target)
        sampler = HostSampler((repo, root))
        paths: list[Path] = []
        try:
            with sampler:
                for index in range(len(prompts)):
                    path = root / f"agent-{index}"
                    _git(["worktree", "add", "-q", "-b", path.name, str(path), base], repo)
                    paths.append(path)
                    link_node_modules(repo, path)
                    lock = repo / "Cargo.lock"
                    if lock.is_file() and not (path / lock.name).exists():
                        shutil.copy2(lock, path / lock.name)

                def run_one(index: int) -> AgentResult:
                    prompt = (
                        "Work in this upstream benchmark checkout. Make the requested changes and "
                        "commit them to the current branch. Do not merge, switch branches, push, or fetch.\n\n"
                        + prompts[index]
                    )
                    return context.runner.run(prompt, paths[index], env=env)

                phases["setup_wall_s"] = time.monotonic() - start
                agents_started = time.monotonic()
                with concurrent.futures.ThreadPoolExecutor(max_workers=len(prompts)) as pool:
                    sessions = list(pool.map(run_one, range(len(prompts))))
                phases["agent_wall_s"] = time.monotonic() - agents_started
                integration_started = time.monotonic()
                for path, session in zip(paths, sessions, strict=True):
                    if not session.ok:
                        notes.append(f"{path.name} session failed")
                        continue
                    if _git(["status", "--porcelain"], path).stdout:
                        _git(["add", "-A"], path)
                        _git(["commit", "-qm", "Capture benchmark agent changes"], path)
                    if _git(["rev-parse", path.name], repo).stdout == base:
                        notes.append(f"{path.name} produced no commit")
                        continue
                    merge = _git(["merge", "--no-edit", path.name], repo, check=False)
                    if merge.exit_code == 0:
                        landed += 1
                        continue
                    if _git(["rev-parse", "--verify", "MERGE_HEAD"], repo, check=False).exit_code:
                        raise RuntimeError(f"merge failed without a conflict: {merge.stderr.strip()}")
                    conflicts += 1
                    before = _git(["rev-parse", "HEAD"], repo).stdout
                    resolution = context.runner.run(
                        f"Resolve the pending merge of {path.name}. Preserve both agents' intended "
                        "changes and complete the current merge commit. Do not rebase, reset, or push.\n"
                        + prompts[int(path.name.rsplit("-", 1)[1])],
                        repo, env=env,
                    )
                    resolvers.append(resolution)
                    pending = _git(["rev-parse", "--verify", "MERGE_HEAD"], repo, check=False).exit_code == 0
                    if pending:
                        _git(["merge", "--abort"], repo)
                    if not pending and resolution.ok and not _git(
                        ["merge-base", "--is-ancestor", path.name, "HEAD"], repo, check=False,
                    ).exit_code:
                        landed += 1
                    else:
                        _git(["reset", "--hard", before], repo)
                        _git(["clean", "-fd"], repo)
                        notes.append(f"{path.name} merge unresolved")
                phases["integration_wall_s"] = time.monotonic() - integration_started
                verify_started = time.monotonic()
                for command in commands:
                    verdict = run_process(command, repo, 900, env)
                    if verdict.exit_code:
                        notes.append(f"merged checkout check {command[0]} failed (exit {verdict.exit_code})")
                        break
                phases["verify_wall_s"] = time.monotonic() - verify_started
        finally:
            if not _git(["rev-parse", "--verify", "MERGE_HEAD"], repo, check=False).exit_code:
                _git(["merge", "--abort"], repo)
            for path in reversed(paths):
                _git(["worktree", "remove", "--force", str(path)], repo)
                _git(["branch", "-D", path.name], repo)
    wall_s = time.monotonic() - start
    sampler.record_retained()
    cpu_after = cpu_seconds()
    all_sessions = [*sessions, *resolvers]
    cost = _sum_metric(all_sessions, "cost_usd")
    calls = _sum_metric(all_sessions, "tool_calls")
    errors = _sum_metric(all_sessions, "tool_errors")
    notes.extend(dict.fromkeys(note for session in all_sessions for note in session.metrics.notes))
    # Per-session first-attempt denominators are unavailable after folding the traces.
    first_try = sessions[0].metrics.first_try_valid_call_rate if len(all_sessions) == 1 else None
    resolver_cost = _sum_metric(resolvers, "cost_usd")
    return PillarMetrics(
        pass_rate=float(verdict.exit_code == 0), total_agents=len(prompts), landed_agents=landed,
        wall_s=wall_s, cpu_s=cpu_after - cpu_before if cpu_after is not None and cpu_before is not None else None,
        cost_usd=cost, effective_cost_per_landed_usd=cost / landed if cost is not None and landed else None,
        wall_per_landed_s=wall_s / landed if landed else None,
        total_tokens=_sum_metric(all_sessions, "total_tokens"), turns=_sum_metric(all_sessions, "turns"),
        cache_read_tokens=_sum_metric(all_sessions, "cache_read_tokens"),
        cache_write_tokens=_sum_metric(all_sessions, "cache_write_tokens"),
        tool_search_calls=_sum_metric(all_sessions, "tool_search_calls"), tool_calls=calls, tool_errors=errors,
        first_try_valid_call_rate=first_try,
        conflicts=conflicts, resolver_turns=_sum_metric(resolvers, "turns"), resolver_cost_usd=resolver_cost,
        coordinator_cost_usd=resolver_cost, notes=notes, **phases, **sampler.summary(),
    )

@contextlib.contextmanager
def boot_sace(
    workspace: Path, track: TrackKind, env: dict[str, str], *,
    server_bin: str | None = None, rust_adapter_bin: str | None = None,
    adapter_idle_secs: int = 600, sace_config: str = "", allow_stale: bool = False,
) -> Iterator[SaceEndpoint]:
    """Import one fresh checkout and serve it over direct SGP.

    sace_config, when set, becomes the checkout's sace.toml before the import, so
    SACE reads it exactly as a committed one (e.g. hono's [adapters.typescript]).
    """
    if track is not TrackKind.SACE_SGP:
        raise ValueError("SACE server requires a SACE track")
    if sace_config:
        config_path = workspace / "sace.toml"
        if config_path.exists():
            raise RuntimeError(f"{config_path} already exists; refusing to overwrite it")
        config_path.write_text(sace_config, encoding="utf-8")
    root = Path(__file__).resolve().parents[2]
    server = _binary("sace-server", server_bin or os.environ.get("SACE_BENCH_SERVER_BIN"), (
        root / "target/release/sace-server", root / "target/debug/sace-server",
    ))
    sgp_name = "sgp.exe" if os.name == "nt" else "sgp"
    sgp = _binary("sgp", env.get("SACE_BENCH_SGP_BIN") or os.environ.get("SACE_BENCH_SGP_BIN"), (
        Path(server).with_name(sgp_name), root / "target/release/sgp", root / "target/debug/sgp",
    ))
    rust = _binary("sace-adapter-rs", rust_adapter_bin or os.environ.get("SACE_BENCH_RUST_ADAPTER_BIN"), (
        root / "adapters/rs/target/release/sace-adapter-rs",
        root / "adapters/rs/target/debug/sace-adapter-rs",
    ))
    server_sources = server_source_roots(root)
    ensure_fresh_binary(server, root, source_roots=server_sources, allow_stale=allow_stale)
    ensure_fresh_binary(sgp, root, source_roots=server_sources, allow_stale=allow_stale)
    ensure_fresh_binary(rust, root, source_roots=rust_adapter_source_roots(root), allow_stale=allow_stale)
    with tempfile.TemporaryDirectory(prefix="server-", dir=workspace.parent) as temporary:
        data = Path(temporary).resolve()
        proc_env = dict(os.environ, **env)
        # Built-in TypeScript validation runs in the server, outside npm's PATH setup.
        local_bin = workspace.resolve() / "node_modules" / ".bin"
        if local_bin.is_dir():
            proc_env["PATH"] = os.pathsep.join((str(local_bin), proc_env.get("PATH", os.defpath)))
        metrics_path = data / "agent-metrics.jsonl"
        proc_env.update(TMPDIR=str(data), SACE_TELEMETRY="1", SACE_TELEMETRY_PATH=str(metrics_path))
        with socket.socket() as bind:
            bind.bind(("127.0.0.1", 0))
            port = bind.getsockname()[1]
        base_url = f"http://127.0.0.1:{port}"
        register = [server, "repo", "register", "--data-dir", str(data), "--id", "benchmark",
                    "--root", str(workspace.resolve()), "--import", "--agent", "benchmark-setup"]
        for adapter in ("python=builtin", "typescript=builtin", "sfc=builtin", "config=builtin",
                        "markdown=builtin", f"rust={rust}"):
            register += ["--adapter", adapter]
        with HostSampler(interval_s=0.1) as import_sample:
            created = run_process(register, data, 900, proc_env)
        if created.exit_code:
            raise RuntimeError(f"SACE repository import failed: {created.stderr[-4000:]}")
        minted = run_process(
            [server, "token", "create", "--data-dir", str(data), "--agent", "benchmark",
             "--role", "admin", "--repo", "benchmark"], data, 60, proc_env,
        )
        if minted.exit_code:
            raise RuntimeError(f"SACE benchmark token creation failed: {minted.stderr[-2000:]}")
        token = json.loads(minted.stdout)["token"]
        with (data / "server.log").open("w+b") as log:
            with subprocess.Popen(
                [server, "serve", "--bind", f"127.0.0.1:{port}", "--data-dir", str(data),
                 "--insecure-http",
                 "--adapter-idle-secs", str(adapter_idle_secs)], cwd=data, env=proc_env,
                stdout=log, stderr=subprocess.STDOUT, start_new_session=os.name == "posix",
            ) as proc:
                try:
                    deadline = time.monotonic() + 30
                    while time.monotonic() < deadline and proc.poll() is None:
                        try:
                            with urllib.request.urlopen(f"{base_url}/healthz", timeout=1) as response:
                                if response.status == 200:
                                    break
                        except OSError:
                            time.sleep(0.05)
                    else:
                        log.seek(0)
                        message = log.read().decode(errors="replace")[-4000:]
                        raise RuntimeError(f"SACE server did not start: {message}")
                    yield SaceEndpoint(
                        f"{base_url}/v1/repos/benchmark/sgp", token, data_dir=data,
                        import_s=created.wall_s, import_peak_rss_mb=import_sample.summary()["peak_rss_mb"],
                        pid=proc.pid, adapter_idle_secs=adapter_idle_secs, metrics_path=metrics_path,
                        server_bin=server,
                        stats_bin=shutil.which(str(Path(server).with_name(
                            "sace.exe" if os.name == "nt" else "sace"
                        ))),
                    )
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        try:
                            proc.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.wait()





def mint_agent_endpoint(endpoint: SaceEndpoint, role: str = "commit",
                        agent: str = "benchmark-agent") -> SaceEndpoint:
    """Mint a scoped (non-admin) token on the trial server for agent-equivalent calls."""
    if endpoint.server_bin is None or endpoint.data_dir is None:
        raise RuntimeError("the trial SACE server does not expose its binary and data directory")
    minted = run_process(
        [endpoint.server_bin, "token", "create", "--data-dir", str(endpoint.data_dir),
         "--agent", agent, "--role", role, "--repo", "benchmark"], endpoint.data_dir, 60,
    )
    if minted.exit_code:
        raise RuntimeError(f"SACE {role} token creation failed: {minted.stderr[-2000:]}")
    return replace(endpoint, token=json.loads(minted.stdout)["token"])

def strip_instruction_files(workspace: Path) -> None:
    """Remove agent scaffolding from the disposable SACE import fixture."""
    for directory, subdirs, filenames in os.walk(workspace):
        subdirs[:] = [name for name in subdirs if name not in {".git", "node_modules", "target"}]
        for name in {"AGENTS.md", "AGENTS.override.md", "CLAUDE.md", "CLAUDE.local.md"}.intersection(filenames):
            (Path(directory) / name).unlink()


def _telemetry_events(path: Path) -> Iterator[dict[str, Any]]:
    for log in (path.with_name(path.name + ".1"), path):
        try:
            with log.open(encoding="utf-8", errors="replace") as stream:
                yield from _json_events(stream)
        except OSError:
            continue


def _coordination_from_events(path: Path) -> dict[str, int | float]:
    """Summarize the metadata available in the current and legacy event formats."""
    starts: dict[str, int] = {}
    first_commits: dict[str, int] = {}
    written: list[int] = []
    clean = conflicts = saves = shown = reused = valid = calls = 0
    has_retries = False
    for event in _telemetry_events(path):
        tool = event.get("tool")
        session = event.get("session_id")
        stamp = event.get("ts_ms")
        timed = isinstance(session, str) and bool(session) and type(stamp) is int and stamp >= 0
        if tool == "initialize":
            if timed:
                starts[session] = min(starts.get(session, stamp), stamp)
            continue
        ok = event.get("ok")
        if type(ok) is bool:
            calls += 1
            valid += ok
        landed = event.get("committed")
        if landed is True or (landed is None and ok is True and tool in ("commit", "apply_edits", "merge_branches")):
            if timed:
                first_commits[session] = min(first_commits.get(session, stamp), stamp)
            symbols = event.get("written_symbols", event.get("staged_symbols"))
            if type(symbols) is int and symbols >= 0:
                written.append(symbols)

        outcome = event.get("rebase_outcome")
        clean += outcome == "clean"
        conflicts += outcome == "conflict" or (
            outcome is None and ok is False
            and event.get("error_code") in ("WriteConflict", "StaleRead")
            and tool in ("rebase_tx", "commit", "apply_edits", "sgp")
        )
        retries = event.get("auto_rebase_retries")
        if type(retries) is int and retries >= 0:
            has_retries = True
            if ok is True:
                saves += retries
        additions = event.get("sibling_additions_shown")
        reuse = event.get("sibling_additions_reused")
        if type(additions) is int and additions >= 0:
            shown += additions
        if type(reuse) is int and reuse >= 0:
            reused += reuse

    ttfc = sorted(stamp - starts[session] for session, stamp in first_commits.items()
                  if session in starts and stamp >= starts[session])
    written.sort()
    score: dict[str, int | float] = {}
    if ttfc:
        score["ttfc_p50_ms"] = ttfc[(len(ttfc) - 1) // 2]
    if written:
        score["slice_granularity_p50"] = written[(len(written) - 1) // 2]
    if clean + saves + conflicts:
        score["clean_rebase_rate"] = (clean + saves) / (clean + saves + conflicts)
    if shown:
        score["sibling_reuse_rate"] = reused / shown
    if has_retries:
        score["sgp_auto_rebase_saves"] = saves
    if calls:
        score["first_try_valid_call_rate"] = valid / calls
    return score


def _coordination_summary(endpoint: SaceEndpoint) -> dict[str, int | float]:
    path = endpoint.metrics_path
    if path is None:
        return {}
    command = [endpoint.stats_bin or "sace", "stats", "--json", "--file", str(path)]
    try:
        result = run_process(command, path.parent, timeout_s=15)
        summary = json.loads(result.stdout) if result.exit_code == 0 else None
    except (OSError, ValueError, subprocess.SubprocessError):
        summary = None
    if isinstance(summary, dict):
        for key in ("coordination_scorecard", "coordination"):
            if isinstance(summary.get(key), dict):
                summary = summary[key]
                break
        score = {}
        # `sace stats --json` reports an undefined ratio (zero denominator) as null, which
        # stays unavailable here (rendered —), never a fake 0.
        for key in ("ttfc_p50_ms", "clean_rebase_rate", "sibling_reuse_rate", "slice_granularity_p50",
                    "sgp_auto_rebase_saves", "first_try_valid_call_rate"):
            value = summary.get(key)
            if type(value) in (int, float) and 0 <= value < float("inf"):
                score[key] = value
        if score:
            return score
    return _coordination_from_events(path)



def collect_coordination(endpoint: SaceEndpoint, baseline: str | None, metrics: PillarMetrics) -> None:
    """Attach telemetry and the final seam verdict before the trial server exits."""
    for name, value in _coordination_summary(endpoint).items():
        setattr(metrics, name, value)
    if baseline is None:
        return
    try:
        reply = endpoint.call("diff_refs", {
            "from": baseline, "to": endpoint.ref, "seam_signals": True, "max_bytes": 0,
        })
    except (OSError, RuntimeError, ValueError, KeyError):
        return
    result = reply.get("result") if reply.get("ok") is True else None
    if isinstance(result, dict):
        signals = result.get("seam_signals")
        verdict = result.get("needs_consolidation")
        if isinstance(signals, list):
            metrics.seam_signals_count = len(signals)
        if type(verdict) is bool:
            metrics.needs_consolidation = verdict


def coordination_baseline(endpoint: SaceEndpoint) -> str | None:
    try:
        reply = endpoint.call("head", {"ref": endpoint.ref})
    except (OSError, RuntimeError, ValueError, KeyError):
        return None
    result = reply.get("result") if reply.get("ok") is True else None
    commit = result.get("commit_id") if isinstance(result, dict) else None
    return commit if isinstance(commit, str) else None
