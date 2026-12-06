#!/usr/bin/env python3
"""A/B benchmark: N agents on N git worktrees vs. N agents on ONE `sace-server`.

Both tracks run the same N-agent concurrent workload against the same generated repository:
every agent rewrites its own function in a shared module (`shared.py`), adds an isolated module
(`agents/agent_<i>.py`), runs the same syntax check + unit tests, and lands one commit.

  Track A (git worktrees): `git worktree add` per agent, edit, check, commit on the agent
      branch, then merge the branches into `main` one at a time. A conflicting merge is aborted
      and the agent redoes its work on top of the new `main` (counted as conflict + retry).
  Track B (sace-server): boot ONE server (`--insecure-http`, bounded `--workers`), import the
      repo once, then N concurrent agents over direct HTTP SGP: `begin_tx`, `write_symbol`,
      `create_container` + `create_symbol`, `run_tests`, `commit` (on a refused commit:
      `rebase_tx` and retry, counted).

A background sampler records the bench process tree every second: RSS, CPU%, cumulative
CPU-seconds, system memory pressure (macOS `memory_pressure`, Linux `MemAvailable`) and disk
used by each track's working state. Track B also scrapes the server's own
`sace_process_rss_bytes` / `sace_process_cpu_seconds_total` from `GET /metrics` when the binary
exports them. Total CPU-seconds come from `getrusage` (self + reaped children, so short-lived
`git` / `python3` processes the 1 s sampler misses are still counted), minus the sampler's own
cost.

Usage:
  cargo build --release -p sace-server
  python3 scripts/worktree_vs_sace_bench.py --quick                  # N=3,5, small repo
  python3 scripts/worktree_vs_sace_bench.py --agents 4 --quick --build   # rebuild server first
  python3 scripts/worktree_vs_sace_bench.py --agents 5,10,20 --repo-files 400 \
      --json-out bench.json --md-out bench.md

Stdlib only. Exits non-zero if any track lands fewer than N commits, a check fails, or the
sampler collected nothing.
"""
from __future__ import annotations
import argparse
import http.client
import json
import os
import resource
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

if __package__:
    from .bench_12_pillars.sgp_client import SgpClient
else:
    from bench_12_pillars.sgp_client import SgpClient


ROOT = Path(__file__).resolve().parent.parent


PY_ADAPTER = ROOT / "adapters" / "py" / "sace_adapter_py.py"


REPO_ID = "bench"


SAMPLE_INTERVAL_S = 1.0


COMMIT_RETRIES = 8


GIT = ["git", "-c", "user.name=bench", "-c", "user.email=bench@example.invalid",
       "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]


CHECK_PY = '''"""Syntax-check every module, then run the unit tests (identical in both tracks)."""
import sys
import unittest
from pathlib import Path

sys.dont_write_bytecode = True
root = Path(__file__).resolve().parent
for path in sorted(root.rglob("*.py")):
    compile(path.read_text(encoding="utf-8"), str(path), "exec")
suite = unittest.defaultTestLoader.discover(str(root / "tests"), top_level_dir=str(root))
result = unittest.TextTestRunner(verbosity=0).run(suite)
sys.exit(0 if result.wasSuccessful() else 1)
'''


class BenchError(RuntimeError):
    """A correctness failure: the benchmark result would be meaningless."""


def shared_fn(i: int, version: int) -> str:
    """Body of agent i's function in `shared.py` (version 0 = original, 1 = edited)."""
    if version == 0:
        return (f"def agent_fn_{i}(x):\n"
                f"    \"\"\"Agent {i}'s transform.\"\"\"\n"
                f"    return x + {i}\n")
    return (f"def agent_fn_{i}(x):\n"
            f"    \"\"\"Agent {i}'s transform (edited by agent {i}).\"\"\"\n"
            f"    scaled = x * 2\n"
            f"    return scaled + {i}\n")


def agent_module(i: int) -> tuple[str, str]:
    """(import header, function body) of agent i's isolated module."""
    return ("import shared", f"def run_{i}():\n    return shared.agent_fn_{i}(1)\n")


def write_fixture(repo: Path, agents: int, repo_files: int) -> None:
    repo.mkdir(parents=True)
    (repo / ".gitignore").write_text("__pycache__/\n*.pyc\n")
    (repo / "check.py").write_text(CHECK_PY)
    shared = ['"""Shared module: every benchmark agent edits its own function."""\n']
    shared += ["\n\n" + shared_fn(i, 0) for i in range(agents)]
    (repo / "shared.py").write_text("".join(shared))
    (repo / "agents").mkdir()
    (repo / "agents" / "__init__.py").write_text('"""Per-agent isolated modules."""\n')
    (repo / "tests").mkdir()
    (repo / "tests" / "__init__.py").write_text('"""Bench tests."""\n')
    checks = "".join(f"        self.assertIsInstance(shared.agent_fn_{i}(1), int)\n"
                     for i in range(agents))
    (repo / "tests" / "test_shared.py").write_text(
        "import unittest\n\nimport shared\n\n\n"
        "class SharedTest(unittest.TestCase):\n"
        "    def test_every_agent_fn_returns_int(self):\n" + checks + "\n\n"
        "if __name__ == \"__main__\":\n    unittest.main()\n")
    pkg = repo / "pkg"
    pkg.mkdir()
    (pkg / "__init__.py").write_text('"""Filler package that makes the repo realistically big."""\n')
    for k in range(repo_files):
        funcs = "".join(f"\n\ndef helper_{k}_{j}(values):\n"
                        f"    \"\"\"Filler helper {j} of module {k}.\"\"\"\n"
                        f"    total = 0\n"
                        f"    for value in values:\n"
                        f"        total += value * {j + 1}\n"
                        f"    return total\n" for j in range(6))
        (pkg / f"mod_{k}.py").write_text(f'"""Filler module {k}."""\n' + funcs)


def edit_shared_text(text: str, i: int) -> str:
    old, new = shared_fn(i, 0), shared_fn(i, 1)
    if text.count(old) != 1:
        raise BenchError(f"agent {i}: original agent_fn_{i} not found exactly once")
    return text.replace(old, new)


def run(cmd: list[str], cwd: Path | None = None, check: bool = True,
        env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, env=env)
    if check and proc.returncode != 0:
        raise BenchError(f"{' '.join(cmd)} (cwd={cwd}) exited {proc.returncode}:\n"
                         f"{proc.stdout[-2000:]}\n{proc.stderr[-2000:]}")
    return proc


def rusage_cpu_s() -> float:
    total = 0.0
    for who in (resource.RUSAGE_SELF, resource.RUSAGE_CHILDREN):
        ru = resource.getrusage(who)
        total += ru.ru_utime + ru.ru_stime
    return total


def parse_cputime_s(text: str) -> float:
    """`[DD-][[HH:]MM:]SS[.frac]` (ps `time`) to seconds; 0.0 on garbage."""
    try:
        days, _, clock = text.rpartition("-")
        secs = 0.0
        for part in clock.split(":"):
            secs = secs * 60 + float(part)
        return secs + (int(days) * 86400 if days else 0)
    except ValueError:
        return 0.0


def dir_usage_bytes(paths: list[Path]) -> int:
    """Allocated bytes under `paths`, each inode counted once (worktrees share nothing, but
    hard links in SACE scratch dirs must not be double counted)."""
    seen: set[tuple[int, int]] = set()
    total = 0
    stack = [p for p in paths if p.exists()]
    while stack:
        path = stack.pop()
        try:
            with os.scandir(path) as it:
                for entry in it:
                    try:
                        st = entry.stat(follow_symlinks=False)
                    except OSError:
                        continue
                    key = (st.st_dev, st.st_ino)
                    if key in seen:
                        continue
                    seen.add(key)
                    total += st.st_blocks * 512
                    if entry.is_dir(follow_symlinks=False):
                        stack.append(Path(entry.path))
        except OSError:
            continue
    return total


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class Sampler(threading.Thread):
    """Samples the whole bench process tree (this process + every descendant) once a second."""

    def __init__(self, disk_paths: list[Path], metrics_port: int | None = None) -> None:
        super().__init__(daemon=True)
        self.disk_paths = disk_paths
        self.metrics_port = metrics_port
        self.samples: list[dict[str, float | int | None]] = []
        self.overhead_cpu_s = 0.0
        # Not `_stop`: on Python <= 3.12 that name shadows `Thread._stop()`, used by join().
        self._stop_event = threading.Event()
        self._t0 = time.monotonic()
        self._last: tuple[float, float] | None = None

    def stop(self) -> None:
        self._stop_event.set()
        self.join()

    def _child(self, cmd: list[str]) -> str:
        """Run a sampler helper; its exact CPU (via `wait4`) is charged to sampler overhead,
        never to the track being measured."""
        env = dict(os.environ, LC_ALL="C")
        try:
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                    env=env)
        except OSError:
            return ""
        out = proc.stdout.read() if proc.stdout else b""
        if proc.stdout:
            proc.stdout.close()
        _, status, usage = os.wait4(proc.pid, 0)
        proc.returncode = os.waitstatus_to_exitcode(status)
        self.overhead_cpu_s += usage.ru_utime + usage.ru_stime
        return out.decode("utf-8", "replace")

    def _tree(self) -> tuple[int, float, int]:
        """(RSS bytes, cumulative CPU-s of live processes, process count) of our tree."""
        rows: dict[int, tuple[int, int, float]] = {}
        for line in self._child(["ps", "-A", "-o", "pid=,ppid=,rss=,time="]).splitlines():
            parts = line.split()
            if len(parts) != 4:
                continue
            try:
                rows[int(parts[0])] = (int(parts[1]), int(parts[2]) * 1024,
                                       parse_cputime_s(parts[3]))
            except ValueError:
                continue
        root = os.getpid()
        children: dict[int, list[int]] = {}
        for pid, (ppid, _, _) in rows.items():
            children.setdefault(ppid, []).append(pid)
        rss, cpu, count, stack = 0, 0.0, 0, [root]
        while stack:
            pid = stack.pop()
            row = rows.get(pid)
            if row is None:
                continue
            rss += row[1]
            cpu += row[2]
            count += 1
            stack.extend(children.get(pid, []))
        return rss, cpu, count

    def _memory_pressure_pct(self) -> float | None:
        if sys.platform == "darwin":
            for line in self._child(["memory_pressure"]).splitlines():
                if "free percentage" in line:
                    try:
                        return 100.0 - float(line.rsplit(":", 1)[1].strip().rstrip("%"))
                    except ValueError:
                        return None
            return None
        try:
            info = {}
            for line in Path("/proc/meminfo").read_text().splitlines():
                key, _, rest = line.partition(":")
                info[key] = int(rest.split()[0])
            return 100.0 * (1 - info["MemAvailable"] / info["MemTotal"])
        except (OSError, KeyError, ValueError, ZeroDivisionError):
            return None

    def _server_metrics(self) -> tuple[int | None, float | None]:
        if self.metrics_port is None:
            return None, None
        try:
            conn = http.client.HTTPConnection("127.0.0.1", self.metrics_port, timeout=2)
            conn.request("GET", "/metrics")
            text = conn.getresponse().read().decode()
            conn.close()
        except (OSError, http.client.HTTPException):
            return None, None
        rss = cpu = None
        for line in text.splitlines():
            if line.startswith("sace_process_rss_bytes "):
                rss = int(float(line.split()[1]))
            elif line.startswith("sace_process_cpu_seconds_total "):
                cpu = float(line.split()[1])
        return rss, cpu

    def sample_once(self) -> None:
        t_cpu0 = time.thread_time()
        rss, tree_cpu, procs = self._tree()
        now = time.monotonic()
        cpu_pct = None
        if self._last is not None and now > self._last[0]:
            cpu_pct = max(0.0, 100.0 * (tree_cpu - self._last[1]) / (now - self._last[0]))
        self._last = (now, tree_cpu)
        server_rss, server_cpu = self._server_metrics()
        self.samples.append({
            "t_s": round(now - self._t0, 3),
            "rss_mb": round(rss / 1e6, 2),
            "cpu_pct": None if cpu_pct is None else round(cpu_pct, 1),
            "tree_cpu_s": round(tree_cpu, 2),
            "procs": procs,
            "mem_pressure_pct": self._memory_pressure_pct(),
            "disk_mb": round(dir_usage_bytes(self.disk_paths) / 1e6, 2),
            "server_rss_mb": None if server_rss is None else round(server_rss / 1e6, 2),
            "server_cpu_s": server_cpu,
        })
        self.overhead_cpu_s += time.thread_time() - t_cpu0

    def run(self) -> None:
        while True:
            self.sample_once()
            if self._stop_event.wait(SAMPLE_INTERVAL_S):
                self.sample_once()
                return


def track_worktrees(fixture: Path, work: Path, agents: int) -> dict[str, object]:
    repo = work / "repo"
    shutil.copytree(fixture, repo)
    run(GIT + ["init", "-q", "-b", "main"], cwd=repo)
    run(GIT + ["add", "-A"], cwd=repo)
    run(GIT + ["commit", "-q", "-m", "fixture"], cwd=repo)
    wt_root = work / "worktrees"
    sampler = Sampler([repo, wt_root])
    cpu0, t0 = rusage_cpu_s(), time.monotonic()
    sampler.start()
    stats = {"conflicts": 0, "retries": 0, "commits": 0, "check_runs": 0}
    lock = threading.Lock()
    errors: list[str] = []

    def apply_and_commit(i: int, wt: Path) -> None:
        shared = wt / "shared.py"
        shared.write_text(edit_shared_text(shared.read_text(), i))
        header, body = agent_module(i)
        (wt / "agents" / f"agent_{i}.py").write_text(f"{header}\n\n\n{body}")
        run(["python3", "-B", "check.py"], cwd=wt)
        with lock:
            stats["check_runs"] += 1
        run(GIT + ["add", "-A"], cwd=wt)
        run(GIT + ["commit", "-q", "-m", f"agent {i}: edit agent_fn_{i}"], cwd=wt)

    def worker(i: int) -> None:
        try:
            wt = wt_root / f"agent-{i}"
            run(GIT + ["worktree", "add", "-q", "-b", f"agent-{i}", str(wt), "main"], cwd=repo)
            apply_and_commit(i, wt)
        except BenchError as e:
            errors.append(str(e))

    threads = [threading.Thread(target=worker, args=(i,)) for i in range(agents)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    if errors:
        sampler.stop()
        raise BenchError("worktree track: " + errors[0])

    # Integrate: merge every agent branch into main, one at a time (a single integrator, as in
    # a merge queue). A conflict means the agent redoes its edit on top of the new main.
    for i in range(agents):
        wt = wt_root / f"agent-{i}"
        for attempt in range(COMMIT_RETRIES):
            merge = run(GIT + ["merge", "-q", "--no-edit", f"agent-{i}"], cwd=repo, check=False)
            if merge.returncode == 0:
                stats["commits"] += 1
                break
            stats["conflicts"] += 1
            run(GIT + ["merge", "--abort"], cwd=repo, check=False)
            stats["retries"] += 1
            run(GIT + ["reset", "-q", "--hard", "main"], cwd=wt)
            apply_and_commit(i, wt)
        else:
            raise BenchError(f"worktree track: agent {i} never merged")
    run(["python3", "-B", "check.py"], cwd=repo)
    wall = time.monotonic() - t0
    sampler.stop()
    cpu = rusage_cpu_s() - cpu0 - sampler.overhead_cpu_s
    final = (repo / "shared.py").read_text()
    for i in range(agents):
        if shared_fn(i, 1) not in final:
            raise BenchError(f"worktree track: agent {i}'s edit is missing from main")
    return summarize("git worktrees", agents, wall, cpu, sampler, stats)


def sgp_result(client: SgpClient, operation: str, arguments: dict) -> dict:
    reply = client.call(operation, arguments)
    if not reply["ok"]:
        raise BenchError(f"{operation} failed: {json.dumps(reply)[:1500]}")
    return reply["result"]


def find_server_bin(explicit: str | None, build: bool) -> Path:
    if build:
        run(["cargo", "build", "--release", "-p", "sace-server"], cwd=ROOT)
    targets = [ROOT / "target"]
    if os.environ.get("CARGO_TARGET_DIR"):
        env_target = Path(os.environ["CARGO_TARGET_DIR"])
        # A fresh `--build` lands in CARGO_TARGET_DIR, so look there first.
        targets.insert(0, env_target if env_target.is_absolute() else ROOT / env_target)
    candidates = [Path(explicit)] if explicit else [
        t / profile / "sace-server" for profile in ("release", "debug") for t in targets]
    for path in candidates:
        if path.is_file() and os.access(path, os.X_OK):
            return path
    found = shutil.which("sace-server")
    if found and not explicit:
        return Path(found)
    raise BenchError("sace-server binary not found; run `cargo build --release -p sace-server` "
                     "or pass --server-bin")


def track_sace(fixture: Path, work: Path, agents: int, server_bin: Path,
               workers: int) -> dict[str, object]:
    repo, data, tmp = work / "repo", work / "sace-data", work / "server-tmp"
    shutil.copytree(fixture, repo)
    tmp.mkdir()
    port = free_port()
    sampler = Sampler([repo, data, tmp], metrics_port=port)
    cpu0, t0 = rusage_cpu_s(), time.monotonic()
    sampler.start()
    stats = {"conflicts": 0, "retries": 0, "commits": 0, "check_runs": 0}
    server: subprocess.Popen[bytes] | None = None
    try:
        tokens = []
        for i in range(agents):
            out = run([str(server_bin), "token", "create", "--data-dir", str(data),
                       "--agent", f"agent-{i}", "--role", "admin", "--repo", REPO_ID])
            tokens.append(json.loads(out.stdout)["token"])
        run([str(server_bin), "repo", "register", "--data-dir", str(data), "--id", REPO_ID,
             "--root", str(repo), "--adapter", f"python=python3,-B,{PY_ADAPTER}",
             "--import", "--agent", "bench-import"])
        env = dict(os.environ, TMPDIR=str(tmp))
        with (work / "server.log").open("wb") as log:
            server = subprocess.Popen(
                [str(server_bin), "serve", "--bind", f"127.0.0.1:{port}", "--data-dir",
                 str(data), "--insecure-http", "--workers", str(workers)],
                stdout=log, stderr=subprocess.STDOUT, env=env)
        deadline = time.monotonic() + 30
        while True:
            try:
                socket.create_connection(("127.0.0.1", port), timeout=1).close()
                break
            except OSError:
                if server.poll() is not None or time.monotonic() > deadline:
                    raise BenchError("sace-server did not start: "
                                     + (work / "server.log").read_text()[-2000:]) from None
                time.sleep(0.05)
        setup_s = time.monotonic() - t0
        url = f"http://127.0.0.1:{port}/v1/repos/{REPO_ID}/sgp"
        coordinator = SgpClient(url, tokens[0], client_name="coordinator")
        outline = sgp_result(coordinator,
            "read_container", {"path": "shared.py"})["outline"]
        sym = {entry["name"]: entry["symbol_id"] for entry in outline}
        lock = threading.Lock()
        errors: list[str] = []

        def worker(i: int) -> None:
            try:
                client = SgpClient(url, tokens[i], client_name=f"agent-{i}")
                tx = sgp_result(client, "begin_tx", {})["tx_id"]
                sgp_result(client, "write_symbol", {"tx_id": tx, "symbol_id": sym[f"agent_fn_{i}"],
                                        "body": shared_fn(i, 1).rstrip("\n")})
                header, body = agent_module(i)
                path = f"agents/agent_{i}.py"
                sgp_result(client, "create_container", {"tx_id": tx, "path": path, "language": "python",
                                            "external_imports": [header]})
                sgp_result(client, "create_symbol", {"tx_id": tx, "path": path,
                                         "body": body.rstrip("\n")})
                check = sgp_result(client, "run_tests", {"tx_id": tx, "command": "python3",
                                             "args": ["-B", "check.py"], "timeout_ms": 300000})
                with lock:
                    stats["check_runs"] += 1
                if not check.get("passed"):
                    raise BenchError(f"agent {i}: run_tests failed: {json.dumps(check)[:1500]}")
                for _attempt in range(COMMIT_RETRIES):
                    out = client.call("commit", {"tx_id": tx, "message": f"agent {i}: edit"})
                    if out.get("ok"):
                        with lock:
                            stats["commits"] += 1
                        return
                    text = json.dumps(out).lower()
                    with lock:
                        stats["retries"] += 1
                        if "conflict" in text:
                            stats["conflicts"] += 1
                    sgp_result(client, "rebase_tx", {"tx_id": tx})
                raise BenchError(f"agent {i}: commit never landed: {json.dumps(out)[:1500]}")
            except (RuntimeError, OSError, http.client.HTTPException, KeyError) as e:
                errors.append(f"agent {i}: {e!r}")

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(agents)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        if errors:
            raise BenchError("sace track: " + errors[0])
        final = sgp_result(coordinator,
            "read_container", {"path": "shared.py", "bodies": True})["files"]["shared.py"]
        for i in range(agents):
            if shared_fn(i, 1).rstrip("\n") not in final:
                raise BenchError(f"sace track: agent {i}'s edit is missing from main")
        wall = time.monotonic() - t0
    finally:
        # Final sample while the server and its adapters are still alive.
        sampler.stop()
        if server is not None and server.poll() is None:
            server.send_signal(signal.SIGTERM)
            try:
                server.wait(timeout=20)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()
    cpu = rusage_cpu_s() - cpu0 - sampler.overhead_cpu_s
    result = summarize("sace-server", agents, wall, cpu, sampler, stats)
    result["setup_s"] = round(setup_s, 2)
    return result


def summarize(track: str, agents: int, wall: float, cpu: float, sampler: Sampler,
              stats: dict[str, int]) -> dict[str, object]:
    samples = sampler.samples
    if not samples:
        raise BenchError(f"{track}: the resource sampler collected no samples")

    def peak(key: str) -> float | None:
        values = [s[key] for s in samples if isinstance(s.get(key), (int, float))]
        return max(values) if values else None

    if stats["commits"] != agents:
        raise BenchError(f"{track}: landed {stats['commits']} of {agents} commits")
    return {
        "track": track, "agents": agents, "wall_s": round(wall, 2),
        "cpu_s": round(max(cpu, 0.0), 2), "peak_rss_mb": peak("rss_mb"),
        "peak_cpu_pct": peak("cpu_pct"), "peak_mem_pressure_pct": peak("mem_pressure_pct"),
        "peak_disk_mb": peak("disk_mb"), "peak_procs": peak("procs"),
        "server_peak_rss_mb": peak("server_rss_mb"), "server_cpu_s": peak("server_cpu_s"),
        "commits": stats["commits"], "conflicts": stats["conflicts"],
        "retries": stats["retries"], "check_runs": stats["check_runs"],
        "commits_per_s": round(stats["commits"] / wall, 2) if wall > 0 else None,
        "sample_count": len(samples), "peak_tree_cpu_s": peak("tree_cpu_s"),
        "samples": samples, "sampler_overhead_cpu_s": round(sampler.overhead_cpu_s, 2),
    }


def fmt(value: object, suffix: str = "") -> str:
    if value is None:
        return "n/a"
    if isinstance(value, float):
        return f"{value:.1f}{suffix}" if abs(value) >= 10 else f"{value:.2f}{suffix}"
    return f"{value}{suffix}"


def markdown(runs: list[dict[str, object]], args: argparse.Namespace) -> str:
    rows = [
        ("Peak RAM (MB, process tree)", "peak_rss_mb"),
        ("Peak memory pressure (%)", "peak_mem_pressure_pct"),
        ("Total CPU-seconds", "cpu_s"),
        ("Peak CPU (%)", "peak_cpu_pct"),
        ("Peak disk (MB)", "peak_disk_mb"),
        ("Wall-clock (s)", "wall_s"),
        ("Conflicts / retries", None),
        ("Commits / s", "commits_per_s"),
        ("Server RSS from /metrics (MB)", "server_peak_rss_mb"),
        ("Server CPU-s from /metrics", "server_cpu_s"),
        ("Resource samples (1 s)", "sample_count"),
    ]
    out = [f"Workload: {args.lang}, {args.repo_files} filler files, "
           f"sace-server --workers {args.workers}, sampled every {SAMPLE_INTERVAL_S:.0f} s.", ""]
    for n in sorted({int(r["agents"]) for r in runs}):
        a = next(r for r in runs if r["agents"] == n and r["track"] == "git worktrees")
        b = next(r for r in runs if r["agents"] == n and r["track"] == "sace-server")
        out += [f"### N = {n} agents", "",
                "| Metric | Git worktrees | sace-server |", "|---|---:|---:|"]
        for label, key in rows:
            if key is None:
                va = f"{a['conflicts']} / {a['retries']}"
                vb = f"{b['conflicts']} / {b['retries']}"
            else:
                va, vb = fmt(a[key]), fmt(b[key])
            out.append(f"| {label} | {va} | {vb} |")
        out.append("")
    return "\n".join(out)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--agents", default=None,
                        help="comma-separated agent counts (default 3,5; e.g. 5,10,20)")
    parser.add_argument("--repo-files", type=int, default=None,
                        help="filler modules in the repo (default 200, 40 with --quick)")
    parser.add_argument("--lang", choices=["python", "rust", "ts"], default="python")
    parser.add_argument("--workers", type=int, default=4, help="sace-server --workers")
    parser.add_argument("--quick", action="store_true", help="small repo smoke run")
    parser.add_argument("--server-bin", help="sace-server binary (default target/release)")
    parser.add_argument("--build", action="store_true",
                        help="run `cargo build --release -p sace-server` first")
    parser.add_argument("--json-out", help="write the full JSON report here")
    parser.add_argument("--md-out", help="write the Markdown table here")
    parser.add_argument("--keep", action="store_true", help="keep the temp dir")
    args = parser.parse_args()
    if args.lang != "python":
        print(f"error: --lang {args.lang} is not implemented yet (needs a fixture, check "
              f"command and adapter wiring); only python runs today", file=sys.stderr)
        return 2
    agent_counts = [int(n) for n in (args.agents or "3,5").split(",") if n.strip()]
    if not agent_counts or min(agent_counts) < 1:
        parser.error("--agents needs positive integers")
    if args.repo_files is None:
        args.repo_files = 40 if args.quick else 200
    if not PY_ADAPTER.is_file():
        print(f"error: python adapter missing at {PY_ADAPTER}", file=sys.stderr)
        return 2
    try:
        server_bin = find_server_bin(args.server_bin, args.build)
    except BenchError as e:
        print(f"error: {e}", file=sys.stderr)
        return 2

    base = Path(tempfile.mkdtemp(prefix="sace-ab-bench-"))
    runs: list[dict[str, object]] = []
    try:
        for n in agent_counts:
            fixture = base / f"n{n}" / "fixture"
            write_fixture(fixture, n, args.repo_files)
            for name, fn in (("git worktrees", lambda w, n=n, f=fixture:
                              track_worktrees(f, w, n)),
                             ("sace-server", lambda w, n=n, f=fixture:
                              track_sace(f, w, n, server_bin, args.workers))):
                work = base / f"n{n}" / name.replace(" ", "-")
                work.mkdir(parents=True)
                print(f"[bench] N={n} {name} ...", file=sys.stderr, flush=True)
                result = fn(work)
                print(f"[bench] N={n} {name}: {result['wall_s']} s wall, "
                      f"{result['cpu_s']} CPU-s, peak {result['peak_rss_mb']} MB",
                      file=sys.stderr, flush=True)
                runs.append(result)
    except BenchError as e:
        print(f"[bench] FAILED: {e}", file=sys.stderr)
        print(f"[bench] work dir kept at {base}", file=sys.stderr)
        return 1
    finally:
        if not args.keep and runs and len(runs) == 2 * len(agent_counts):
            shutil.rmtree(base, ignore_errors=True)
    report = {"lang": args.lang, "repo_files": args.repo_files, "workers": args.workers,
              "server_bin": str(server_bin), "platform": sys.platform, "runs": runs}
    if args.json_out:
        Path(args.json_out).write_text(json.dumps(report, indent=2) + "\n")
    table = markdown(runs, args)
    if args.md_out:
        Path(args.md_out).write_text(table + "\n")
    print(table)
    return 0


if __name__ == "__main__":
    sys.exit(main())
