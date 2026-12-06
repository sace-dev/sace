"""Contended build, swarm coordination, stacked-wave, and cleanup scenarios."""

from __future__ import annotations

import os
import re
import signal
import shutil
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, nullcontext
from pathlib import Path

from ..models import PillarMetrics, RepoKind, TrackKind
from .core_pillars import VITEST_GLOBALS, is_mock, merge_fixture, project_checks, run_agent, sace_call
from .core_pillars import capture_quality, mock_quality, quality_baseline

EPIC_RULES = (
    "request id with absent-header fallback",
    "method allowlist with case-sensitive HTTP tokens",
    "case-insensitive header name matching",
    "prefix matcher that respects path segment boundaries",
    "strict Content-Length parser with overflow handling",
    "status classifier for redirect and client error",
    "host header parser preserving a bracketed IPv6 host",
    "query parameter parser that preserves repeated keys",
    "cache-control max-age parser with missing and malformed cases",
    "bearer scheme parser preserving credential bytes",
    "cookie selector respecting exact cookie names",
    "media type parser stripping only parameters",
    "API version parser rejecting fractional values",
    "probe response builder for HEAD requests",
    "path suffix matcher distinguishing encoded slashes",
    "Vary header update avoiding duplicate names",
    "router diagnostic for a failed method match",
    "public router export for the diagnostics helper",
    "routing hub coverage for empty request paths",
    "middleware hub coverage for missing optional headers",
)

def effective_cost(total_cost, landed):
    """A run without any landed features has no per-feature cost."""
    return total_cost / landed if total_cost is not None and landed else None

def feature_assignment(agents):
    if not 1 <= agents <= len(EPIC_RULES):
        raise ValueError("coordinated swarm supports 1 to 20 workers")
    shared = agents // 5
    epic = EPIC_RULES[:agents - shared] + EPIC_RULES[len(EPIC_RULES) - shared:]
    return [
        (f"feature-{index + 1:02}", rule, index >= agents - shared)
        for index, rule in enumerate(epic)
    ]



STRESS_TELEMETRY = (
    "p95_rss_mb", "p95_cpu_pct", "peak_processes", "load_avg_1m_peak", "swap_delta_mb", "oom_kills",
    "psi_cpu_some_ms", "psi_mem_some_ms", "psi_mem_full_ms", "psi_io_some_ms",
    "disk_read_mb", "disk_write_mb", "baseline_repo_mb", "peak_disk_delta_mb", "retained_disk_mb",
)

def stress_result(wall, landed, agents, resources, wait):
    result = PillarMetrics(
        total_agents=agents, landed_agents=landed, pass_rate=landed / agents,
        wall_s=wall, cpu_s=resources.get("cpu_seconds"),
        peak_rss_mb=resources.get("peak_rss_mb"),
        peak_cpu_pct=resources.get("peak_cpu_pct"),
        peak_disk_mb=resources.get("peak_disk"),
        cost_usd=0.0, throughput_per_s=landed / wall if wall else None,
        lock_wait_s=wait,
    )
    for name in STRESS_TELEMETRY:
        if resources.get(name) is not None:
            setattr(result, name, resources[name])
    return result

@contextmanager
def worker_worktrees(ctx, directories):
    """Create detached worktrees only inside the disposable upstream fixture."""
    created = []
    try:
        for path in directories:
            path.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(
                ["git", "worktree", "add", "--detach", str(path), "HEAD"],
                cwd=ctx.workspace, env=ctx.env, check=True, capture_output=True,
            )
            created.append(path)
            if ctx.repo == RepoKind.HONO:
                (path / "node_modules").symlink_to(
                    ctx.workspace / "node_modules", target_is_directory=True
                )
            lock = ctx.workspace / "Cargo.lock"
            if lock.is_file() and not (path / lock.name).exists():
                shutil.copy2(lock, path / lock.name)
        yield
    finally:
        errors = []
        for path in reversed(created):
            removal = subprocess.run(
                ["git", "worktree", "remove", "--force", str(path)],
                cwd=ctx.workspace, env=ctx.env, capture_output=True,
            )
            if removal.returncode:
                errors.append(path.name)
        if errors:
            raise RuntimeError(f"failed to remove trial worktrees: {', '.join(errors)}")

def run_build(command, directory, env, tail=None):
    """Run a build with a bounded lifetime and timestamp Cargo lock messages.

    tail, when given, receives the last output lines for a failure reason.
    """
    started = time.monotonic()
    lock_since = None
    lock_wait = 0.0
    with subprocess.Popen(
        command, cwd=directory, env=env, stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT, text=True, encoding="utf-8", errors="replace",
        start_new_session=True, bufsize=1,
    ) as process:
        timed_out = threading.Event()

        def kill_group():
            timed_out.set()
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

        timer = threading.Timer(900, kill_group)
        timer.start()
        try:
            for line in process.stdout:
                if tail is not None:
                    tail.append(line.rstrip("\n"))
                    del tail[:-12]
                now = time.monotonic()
                if "Blocking waiting for file lock" in line:
                    if lock_since is None:
                        lock_since = now
                elif lock_since is not None:
                    lock_wait += now - lock_since
                    lock_since = None
            status = process.wait()
        finally:
            timer.cancel()
            timer.join()
    elapsed = time.monotonic() - started
    if lock_since is not None:
        lock_wait += time.monotonic() - lock_since
    return status == 0 and not timed_out.is_set(), lock_wait, elapsed



def _build_failure(directory_label, command, detail):
    text = " | ".join(line.strip() for line in detail if line.strip())[-1200:]
    return f"{directory_label}: {' '.join(command)} failed" + (f": {text}" if text else "")

def run_stress(ctx):
    from ..runners import HostSampler, cpu_seconds

    if ctx.workspace is None:
        raise ValueError("stress scenario requires the upstream fixture")
    checks = project_checks(ctx.repo)
    if ctx.repo == RepoKind.AXUM:
        checks = checks[-1:]

    cpu_before = cpu_seconds()
    failures = []
    if ctx.sgp:
        def sace_build(index):
            wait = 0.0
            for command, *args in checks:
                response = sace_call(ctx.sgp, "run_tests", {
                    "ref": ctx.sgp.ref, "projection": "delta",
                    "command": command, "args": args, "timeout_ms": 300000,
                })
                wait = (None if wait is None or "queue_wait_ms" not in response
                        else wait + response["queue_wait_ms"] / 1000)
                if not response["passed"]:
                    output = (str(response.get("stdout", "")) + "\n" + str(response.get("stderr", ""))).splitlines()
                    failures.append(_build_failure(f"agent {index}", (command, *args), output[-12:]))
                    return False, wait
            return True, wait

        # The launcher owns and shuts down the ephemeral service. Measure its
        # process tree and, like the worktree track, the checkout plus trial storage.
        data_dir = getattr(ctx.sgp, "data_dir", None)
        sampler = HostSampler(worktree_paths=[path for path in (ctx.workspace, data_dir) if path])
        # Setup is the repository import, which ran when the trial server booted.
        setup = getattr(ctx.sgp, "import_s", None)
        with sampler, ThreadPoolExecutor(max_workers=ctx.agents) as pool:
            started = time.monotonic()
            outcomes = list(pool.map(sace_build, range(ctx.agents)))
            wall = time.monotonic() - started
        sampler.record_retained()
        resources = sampler.summary()
        resources["peak_disk"] = resources["peak_disk_mb"]
    else:
        with tempfile.TemporaryDirectory(prefix="build-ramp-", dir=ctx.workspace.parent) as temp:
            root = Path(temp)
            directories = [root / f"worker-{index:02}" for index in range(ctx.agents)]
            sampler = HostSampler(worktree_paths=[ctx.workspace, root])

            def worktree_build(directory):
                env = dict(ctx.env, LC_ALL="C")
                if ctx.repo == RepoKind.AXUM:
                    target = (root / "shared-target"
                              if ctx.track == TrackKind.WORKTREE_SHARED_TARGET
                              else directory / "target")
                    env["CARGO_TARGET_DIR"] = str(target)
                wait = 0.0
                for command in checks:
                    tail = []
                    passed, lock, _ = run_build(command, directory, env, tail)
                    wait += lock
                    if not passed:
                        failures.append(_build_failure(directory.name, command, tail))
                        return False, wait
                return True, wait

            with sampler:
                setup_started = time.monotonic()
                with worker_worktrees(ctx, directories):
                    setup = time.monotonic() - setup_started
                    with ThreadPoolExecutor(max_workers=ctx.agents) as pool:
                        started = time.monotonic()
                        outcomes = list(pool.map(worktree_build, directories))
                        wall = time.monotonic() - started
            sampler.record_retained()
            resources = sampler.summary()
            resources["peak_disk"] = resources["peak_disk_mb"]

    cpu_after = cpu_seconds()
    if not ctx.sgp and cpu_before is not None and cpu_after is not None:
        resources["cpu_seconds"] = cpu_after - cpu_before
    waits = [wait for _, wait in outcomes]
    wait_total = sum(waits) if all(wait is not None for wait in waits) else None
    landed = sum(passed for passed, _ in outcomes)
    result = stress_result(wall, landed, ctx.agents, resources, wait_total)
    # Builds are the agents' work; a build ramp has no merge or separate verify step.
    result.setup_wall_s, result.agent_wall_s = setup, wall
    result.integration_wall_s = result.verify_wall_s = 0.0
    result.wall_s = (setup or 0.0) + wall
    if landed < ctx.agents:
        result.failure_reason = (f"{ctx.agents - landed}/{ctx.agents} builds failed; first: "
                                 + (failures[0] if failures else "no build output was captured"))
    if ctx.sgp and wait_total is None:
        result.notes.append("This server did not report admission queue wait.")
    if ctx.sgp:
        result.notes.append("Peak CPU covers sampled process trees, including the local server.")
    if not ctx.sgp and ctx.repo == RepoKind.AXUM:
        result.notes.append("Cargo lock wait is estimated from live build output.")
    return result

def run_coordinated(ctx):
    from ..runners import run_worktree

    assignments = feature_assignment(ctx.agents)
    known = {feature for feature, _, _ in assignments}
    recipe = "\n".join(
        f"{feature}: {rule} ({'shared hub' if shared else 'dedicated module'})"
        for feature, rule, shared in assignments
    )
    base = quality_baseline(ctx)
    started = time.monotonic()
    coordinator_started = time.monotonic()
    coordinator = run_agent(
        ctx, "Inspect this checkout read-only. Make an implementation plan "
        "for this frozen request-diagnostics epic. For each listed feature, "
        "choose existing API integration points and a focused test. Keep "
        "dedicated-module changes in distinct files except where registration "
        "is unavoidable. Shared-hub features should edit existing hubs. Return "
        "a JSON object mapping the feature IDs to plan strings.\n" + recipe,
    )
    coordinator_s = time.monotonic() - coordinator_started
    if not coordinator.ok:
        raise RuntimeError("swarm coordinator failed")
    plan = coordinator.observation()
    if set(plan) != known or not all(isinstance(value, str) for value in plan.values()):
        raise ValueError("swarm coordinator changed the frozen epic")

    checks = project_checks(ctx.repo)
    commands = " && ".join(" ".join(command) for command in checks)
    prompts = [
        f"Implement only {feature} ({rule}). Coordinator plan: {plan[feature]}. "
        f"Add focused tests and verify in your own lane with {commands}. "
        f"Commit the tested change with a message starting with {feature}."
        for feature, rule, _ in assignments
    ]
    if not ctx.sgp:
        # Verify the integrated branch with the same full checks list as SACE.
        result = run_worktree(ctx, prompts, checks)
        # The coordinator's planning session is agent time on both tracks.
        result.agent_wall_s = (result.agent_wall_s or 0.0) + coordinator_s
    else:
        from ..runners import HostSampler
        from .core_pillars import sace_integration_s, sace_trial_paths

        def sace_feature(prompt):
            prompt += f" Land your feature on {ctx.sgp.ref} and return its commit_id in a JSON object."
            if not ctx.runner.zero_instructions:
                if ctx.track is TrackKind.SACE_SGP:
                    prompt += " Use sgp to stage, test and commit the feature."
                else:
                    prompt += (
                        " Stage and test in your SACE transaction. "
                        "If the branch advances, use rebase_tx and check again."
                    )
            return run_agent(ctx, prompt)

        sampler = HostSampler(worktree_paths=sace_trial_paths(ctx))
        with sampler:
            workers_started = time.monotonic()
            with ThreadPoolExecutor(max_workers=ctx.agents) as pool:
                workers = list(pool.map(sace_feature, prompts))
            agent_s = coordinator_s + time.monotonic() - workers_started
            # Integration: export the landed ref to Git, the counterpart of the worktree merges.
            integration_s = sace_integration_s(ctx, base)
            verify_started = time.monotonic()
            landed_ids = set()
            for response in workers:
                if response.ok:
                    commit = response.observation().get("commit_id")
                    if isinstance(commit, str) and len(commit) == 64:
                        landed_ids.add(commit)
            observed = sace_call(ctx.sgp, "log_commits", {"ref": ctx.sgp.ref, "limit": ctx.agents + 1})
            reachable = {entry["commit_id"] for entry in observed["commits"]
                         if entry["message"] and entry["message"].split(maxsplit=1)[0].rstrip(":") in known}
            green = True
            for command, *args in checks:
                green &= sace_call(ctx.sgp, "run_tests", {
                    "ref": ctx.sgp.ref, "projection": "delta",
                    "command": command, "args": args,
                })["passed"]
            verify_s = time.monotonic() - verify_started
        sampler.record_retained()
        landed = len(landed_ids & reachable) if green else 0
        result = PillarMetrics(total_agents=ctx.agents, landed_agents=landed,
                               pass_rate=landed / ctx.agents, **sampler.summary())
        result.setup_wall_s, result.agent_wall_s = coordinator_started - started, agent_s
        result.integration_wall_s, result.verify_wall_s = integration_s, verify_s
        if not green:
            result.failure_reason = "the integrated SACE ref failed its project checks"
        elif not landed:
            result.failure_reason = "no worker returned a commit_id reachable on the trial ref"
        for key in ("total_tokens", "cost_usd", "tool_search_calls", "tool_calls",
                    "tool_errors", "turns"):
            values = [getattr(worker.metrics, key) for worker in workers]
            if all(value is not None for value in values):
                setattr(result, key, sum(values))

    result.wall_s = time.monotonic() - started
    if result.pass_rate == 0.0:
        result.landed_agents = 0
    elif result.landed_agents is not None:
        result.pass_rate = result.landed_agents / ctx.agents
    result.coordinator_cost_usd = coordinator.metrics.cost_usd
    for key in ("total_tokens", "cost_usd", "tool_search_calls", "turns"):
        worker_value, coordinator_value = getattr(result, key), getattr(coordinator.metrics, key)
        setattr(result, key, worker_value + coordinator_value
                if worker_value is not None and coordinator_value is not None else None)
    result.effective_cost_per_landed_usd = effective_cost(result.cost_usd, result.landed_agents)
    result.wall_per_landed_s = effective_cost(result.wall_s, result.landed_agents)
    # Quality runs after wall_s is recorded, so its lint and holdout time is not charged.
    return capture_quality(ctx, base, result)

def p3_coordinated_swarm(ctx):
    if ctx.agents < 1:
        raise ValueError("swarm size must be positive")
    if ctx.scope == "stress":
        if is_mock(ctx):
            return stress_result(
                2.0, ctx.agents, ctx.agents,
                {"cpu_seconds": 3.0, "peak_rss_mb": 95.0,
                 "peak_cpu_pct": 150.0, "peak_disk": 220.0}, 0.05,
            )
        return run_stress(ctx)
    if is_mock(ctx):
        landed = max(1, ctx.agents - int(ctx.track == TrackKind.WORKTREE))
        coordinator = 0.03
        resolver = 0.02 if ctx.track == TrackKind.WORKTREE else 0.0
        cost = ctx.agents * 0.1 + coordinator + resolver
        return PillarMetrics(
            total_agents=ctx.agents, landed_agents=landed, pass_rate=landed / ctx.agents,
            wall_s=10, wall_per_landed_s=10 / landed, cost_usd=cost,
            effective_cost_per_landed_usd=effective_cost(cost, landed),
            coordinator_cost_usd=coordinator, resolver_cost_usd=resolver, **mock_quality(ctx),
        )
    return run_coordinated(ctx)

def p6_multi_wave_drift(ctx):
    if is_mock(ctx):
        return PillarMetrics(rebase_s=0.2, rebuild_s=2.1, conflicts=1, pass_rate=1.0, **mock_quality(ctx))
    fixture = drift_fixture(ctx.repo)
    measure = sace_waves if ctx.sgp else git_waves
    base = quality_baseline(ctx)
    result = measure(ctx, *fixture)
    result.notes.append("Rebase measures restacking and scripted repair; rebuild time tracks tests.")
    return capture_quality(ctx, base, result)

def p7_fault_isolation(ctx):
    agents = 20
    if is_mock(ctx):
        return PillarMetrics(
            total_agents=agents, landed_agents=agents - 3, pass_rate=1.0,
            healthy_degradation=False, remaining_locks=0, remaining_temp_paths=0,
            reclaimed_mb=105.0,
        )
    return measure_fault_isolation(ctx, agents)

def p9_seam_hygiene(ctx):
    keys = ("duplicate_helpers_before", "dead_exports_before", "changed_lines_before",
            "duplicate_helpers_after", "dead_exports_after", "changed_lines_after")
    if is_mock(ctx):
        before = (2, 1, 140)
        after = (0, 0, 109) if ctx.track is TrackKind.SACE_SGP else before
        return PillarMetrics(**dict(zip(keys, before + after)), pass_rate=1.0, **mock_quality(ctx))

    lanes = seam_fixture(ctx.repo)
    measure = measure_sace_seams if ctx.sgp else measure_worktree_seams
    base = quality_baseline(ctx)
    before, after, result = measure(ctx, lanes)
    for key, value in zip(keys, before + after, strict=True):
        setattr(result, key, value)
    result.notes.append("Counts cover the planted seams. Changed lines count additions from the empty fixture baseline.")
    return capture_quality(ctx, base, result)
def fault_commands():
    return {
        "syntax": "compile('def broken(:', 'fault-syntax.py', 'exec')",
        "timeout": "import time\nwhile True: time.sleep(60)",
        "crash": "import os; os._exit(73)",
    }

def fault_matched(fault, result):
    if fault == "syntax":
        return result["exit_code"] == 1 and "SyntaxError" in result.get("stderr", "")
    if fault == "timeout":
        return result["timed_out"]
    return result["exit_code"] == 73

def current_tree_rss_mb():
    """Current, rather than peak, RSS for this harness and its descendants."""
    proc = Path("/proc")
    if not (proc / "self" / "stat").is_file():
        return None
    children = {}
    own_rss = 0
    for item in proc.iterdir():
        if item.name.isdecimal():
            try:
                fields = (item / "stat").read_text().rsplit(")", 1)[-1].split()
                pid, rss = int(item.name), max(0, int(fields[21]))
                children.setdefault(int(fields[1]), []).append((pid, rss))
                if pid == os.getpid():
                    own_rss = rss
            except (OSError, ValueError, IndexError):
                continue
    stack = [os.getpid()]
    pages = own_rss
    while stack:
        for child, rss in children.get(stack.pop(), ()):
            pages += rss
            stack.append(child)
    return pages * os.sysconf("SC_PAGE_SIZE") / (1024 * 1024)

def measure_fault_isolation(ctx, agents):
    from ..runners import HostSampler, run_process

    endpoint = ctx.sgp
    checks = project_checks(ctx.repo)[-1:]
    faults = fault_commands()
    healthy = agents - len(faults)
    if ctx.workspace is None:
        raise ValueError("fault isolation requires the upstream fixture")
    artifacts = []

    def sace_run(command, **params):
        executable, *args = command
        return sace_call(endpoint, "run_tests", {
            "command": executable, "args": args, "projection": "delta", **params,
        })

    def local_run(command, path, timeout_s):
        result = run_process(command, path, timeout_s, ctx.env)
        return {"passed": result.exit_code == 0, "exit_code": result.exit_code,
                "stderr": result.stderr, "timed_out": result.timed_out}

    def run_trial(root, inject):
        lanes = [None] * healthy + (list(faults) if inject else [])
        directories = [root / f"lane-{index:02}" for index in range(len(lanes))]
        artifacts.extend(directories)

        def run_lane(index):
            fault = lanes[index]
            if fault is None:
                return all(
                    (sace_run(check, ref=endpoint.ref, timeout_ms=300000)["passed"] if endpoint
                     else local_run(check, directories[index], 900)["passed"])
                    for check in checks
                )
            command = ("python3", "-c", faults[fault])
            if endpoint:
                tx = sace_call(endpoint, "begin_tx", {"ref": endpoint.ref})["tx_id"]
                try:
                    result = sace_run(command, tx_id=tx, timeout_ms=1000 if fault == "timeout" else 30000)
                    if result.get("workspace") and not result.get("workspace_sync"):
                        artifacts.append(Path(result["workspace"]))
                finally:
                    sace_call(endpoint, "abort", {"tx_id": tx})
            else:
                result = local_run(command, directories[index], 1 if fault == "timeout" else 30)
            return fault_matched(fault, result)

        worktrees = worker_worktrees(ctx, directories) if not endpoint else nullcontext()
        with worktrees, ThreadPoolExecutor(max_workers=len(lanes)) as pool:
            return list(pool.map(run_lane, range(len(lanes))))

    before_locks = sace_call(endpoint, "gc_sweep", {})["active_txs"] if endpoint else 0
    with tempfile.TemporaryDirectory(prefix="fault-trial-", dir=ctx.workspace.parent) as temp:
        root = Path(temp)
        baseline = run_trial(root / "baseline", False)
        sampler = HostSampler(worktree_paths=[root], interval_s=0.1)
        with sampler:
            start = time.monotonic()
            faulted = run_trial(root / "faulted", True)
            wall = time.monotonic() - start
        remaining_temps = sum(path.exists() for path in artifacts)
    if endpoint:
        remaining_locks = max(0, sace_call(endpoint, "gc_sweep", {})["active_txs"] - before_locks)
    else:
        remaining_locks = sum(1 for _ in (ctx.workspace / ".git").rglob("index.lock"))
    peak = sampler.summary()["peak_rss_mb"]
    after_rss = current_tree_rss_mb()
    reclaimed = max(0.0, peak - after_rss) if peak is not None and after_rss is not None else None
    after = faulted[:healthy]
    clean = all(baseline) and all(after) and all(faulted[healthy:]) and not (
        remaining_locks or remaining_temps
    )
    return PillarMetrics(
        total_agents=agents, landed_agents=sum(after), wall_s=wall, cost_usd=0.0,
        healthy_degradation=any(was_ok and not is_ok for was_ok, is_ok in zip(baseline, after, strict=True)),
        remaining_locks=remaining_locks, remaining_temp_paths=remaining_temps,
        reclaimed_mb=reclaimed, pass_rate=float(clean),
        notes=["Degradation tracks a newly failing healthy lane. "
               "Cleanup counts open transaction pins on SACE and Git index locks on worktree."],
        **sampler.summary(),
    )

def drift_fixture(repo):
    files, original_check, _ = merge_fixture(repo)
    if repo == RepoKind.AXUM:
        files["added"] = (
            "axum/tests/benchmark_merge/wave_two.rs", '#[path = "api.rs"]\nmod api;\n\n',
            "pub fn consume() -> u16 { api::status() }\n\n",
            "pub fn consume() -> u16 { api::status(204) }\n\n",
        )
        third = ("axum/tests/benchmark_merge_wave_three.rs",
                 '#[path = "benchmark_merge/wave_two.rs"]\nmod wave_two;\n\n',
                 "#[test]\nfn stacked_waves() { assert_eq!(wave_two::consume(), 204); }\n\n")
        final_check = ("cargo", "test", "--offline", "-p", "axum",
                       "--test", "benchmark_merge_wave_three")
    else:
        files["added"] = (
            "src/benchmark-merge/wave-two.ts", "import { status } from './api'\n\n",
            "export function consume(): number { return status() }\n\n",
            "export function consume(): number { return status(204) }\n\n",
        )
        third = ("src/benchmark-merge/wave-three.test.ts",
                 "import { consume } from './wave-two'\n\n" + VITEST_GLOBALS,
                 "const stacked = it('stacked waves', () => expect(consume()).toBe(204))\n\n")
        final_check = ("./node_modules/.bin/vitest", "run", "--globals", third[0])
    files["third"] = (*third, third[-1])
    return files, original_check, final_check

def git_waves(ctx, files, original_check, final_check):
    from ..runners import run_process
    from .db_pillars import git_trial

    work = ctx.workspace

    def git(*args):
        return git_trial(work, ctx.env, *args)

    def write(part, updated=False):
        relative, header, base, changed = files[part]
        path = work / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(header + (changed if updated else base), encoding="utf-8")
        git("add", relative)

    def check(command):
        receipt = run_process(command, work, env=ctx.env)
        if receipt.exit_code:
            raise RuntimeError(f"stacked wave check failed: {receipt.stderr[-2000:]}")
        return receipt.wall_s

    write("api")
    write("existing")
    git("commit", "-qm", "Wave one implements shared API")
    git("switch", "-c", "wave-one")
    git("switch", "-c", "wave-two")
    write("added")
    git("commit", "-qm", "Wave two consumes the shared API")
    old_wave_two = git("rev-parse", "HEAD")
    git("switch", "-c", "wave-three")
    write("third")
    git("commit", "-qm", "Wave three tests the consumer")
    check(final_check)
    git("switch", "wave-one")
    write("api", True)
    write("existing", True)
    git("commit", "-qm", "Wave 1.5 refactors the shared helper")
    check(original_check)
    git("switch", "wave-two")
    start = time.monotonic()
    git("rebase", "wave-one")
    git("switch", "wave-three")
    git("rebase", "--onto", "wave-two", old_wave_two)
    rebase = time.monotonic() - start
    rejected = run_process(final_check, work, env=ctx.env)
    if rejected.exit_code == 0 or rejected.timed_out:
        raise RuntimeError("stacked wave control failed to expose API drift")
    start = time.monotonic()
    git("switch", "wave-two")
    write("added", True)
    git("commit", "-qm", "Repair stale consumer")
    git("switch", "wave-three")
    git("rebase", "wave-two")
    rebase += time.monotonic() - start
    rebuild = rejected.wall_s + check(original_check) + check(final_check)
    return PillarMetrics(rebase_s=rebase, rebuild_s=rebuild, conflicts=1, pass_rate=1.0)

def sace_waves(ctx, files, original_check, final_check):
    from .db_pillars import tx_commit

    endpoint = ctx.sgp

    def create(part):
        path, header, body, _ = files[part]
        return [
            {"op": "create_container", "path": path,
             "external_imports": header.splitlines(keepends=True)},
            {"op": "create_symbol", "path": path, "body": body},
        ]

    def tool(name, **params):
        return sace_call(endpoint, name, params)

    def check(command, **params):
        executable, *args = command
        started = time.monotonic()
        receipt = tool("run_tests", command=executable, args=args, projection="delta", **params)
        if not receipt["passed"]:
            raise RuntimeError(f"stacked wave check failed: {receipt['stderr'][-2000:]}")
        return time.monotonic() - started

    operations = create("api") + create("existing")
    seeded, _ = tx_commit(endpoint, operations, "Wave one publishes shared API")
    known = {part: seeded["results"][index]["result"]["symbol_id"]
             for part, index in (("api", 1), ("existing", 3))}
    pending = []
    try:
        wave2 = tool("begin_tx", ref=endpoint.ref)["tx_id"]
        pending.append(wave2)
        added = tool("stage_batch", tx_id=wave2, ops=create("added"))["results"][-1]["result"]["symbol_id"]
        wave3 = tool("begin_tx", ref=endpoint.ref)["tx_id"]
        pending.append(wave3)
        tool("stage_batch", tx_id=wave3, ops=create("third"))
        tx_commit(endpoint, [
            {"op": "write_symbol", "symbol_id": symbol, "body": files[part][-1]}
            for part, symbol in known.items()
        ], "Wave 1.5 refactors shared helper")
        check(original_check, ref=endpoint.ref)
        start = time.monotonic()
        preview = tool("preview_tx", tx_id=wave2)
        conflicted = not preview["would_commit"]
        tool("rebase_tx", tx_id=wave2)
        tool("stage_batch", tx_id=wave2, ops=[
            {"op": "write_symbol", "symbol_id": added, "body": files["added"][-1]},
        ])
        tool("commit", tx_id=wave2, message="Land rebased consumer")
        pending.remove(wave2)
        tool("rebase_tx", tx_id=wave3)
        rebase = time.monotonic() - start
        rebuild = check(original_check, tx_id=wave3) + check(final_check, tx_id=wave3)
        tool("commit", tx_id=wave3, message="Land stacked coverage")
        pending.remove(wave3)
        return PillarMetrics(rebase_s=rebase, rebuild_s=rebuild, conflicts=int(conflicted),
                             pass_rate=float(conflicted))
    finally:
        for tx_id in reversed(pending):
            tool("abort", tx_id=tx_id)

def seam_fixture(repo):
    if repo == RepoKind.AXUM:
        root = "axum/src/benchmark_seams/"
        module = root + "lane_{lane}.rs"
        test_path = "axum/tests/benchmark_seam_{lane}.rs"
        header = '#[path = "../src/benchmark_seams/lane_{lane}.rs"]\nmod lane;\n\n'
        helper = "pub fn get_shared_route_status() -> u16 { 204 }\n\n"
        dead = "pub fn get_unused_route_status() -> u16 { 418 }\n\n"
        consumer = "pub fn serve_route() -> u16 { get_shared_route_status() }\n\n"
        test = "#[test]\nfn benchmark_seam() { assert_eq!(lane::serve_route(), 204); }\n\n"
        check = ("cargo", "test", "--offline", "-p", "axum", "--test", "benchmark_seam_{lane}")
    else:
        root = "src/benchmark-seams/"
        module = root + "lane-{lane}.ts"
        test_path = root + "lane-{lane}.test.ts"
        header = "import {{ serve_route }} from './lane-{lane}'\n\n"
        helper = "export function get_shared_route_status(): number { return 204 }\n\n"
        dead = "export function get_unused_route_status(): number { return 418 }\n\n"
        consumer = "export function serve_route(): number { return get_shared_route_status() }\n\n"
        test = "const benchmarkSeam = it('serves the route', () => expect(serve_route()).toBe(204))\n\n"
        check = ("./node_modules/.bin/vitest", "run", "--globals", test_path)
    return [
        ({module.format(lane=lane): ("", [helper, dead, consumer]),
          test_path.format(lane=lane): (header.format(lane=lane)
                                       + (VITEST_GLOBALS if repo == RepoKind.HONO else ""), [test])},
         tuple(arg.format(lane=lane) for arg in check))
        for lane in ("a", "b", "c")
    ]

def seam_counts(sources):
    """Measure the planted seam across identical test and implementation paths."""
    shared = sum(len(re.findall(r"\b(?:fn|function)\s+get_shared_route_status\b", source))
                 for source in sources)
    dead = sum(len(re.findall(r"\b(?:fn|function)\s+get_unused_route_status\b", source))
               for source in sources)
    usages = sum(len(re.findall(r"\bget_unused_route_status\s*\(", source)) for source in sources)
    return max(0, shared - 1), max(0, 2 * dead - usages), sum(
        len(source.splitlines()) for source in sources
    )

def measure_worktree_seams(ctx, lanes):
    from ..runners import run_process
    from .db_pillars import git_trial

    work = ctx.workspace

    def build(directory, check):
        receipt = run_process(check, directory, env=ctx.env)
        if receipt.exit_code:
            raise RuntimeError(f"seam feature check failed: {receipt.stderr[-2000:]}")

    def create_lane(index, directory):
        files, check = lanes[index]
        for relative, (header, declarations) in files.items():
            path = directory / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(header + "".join(declarations), encoding="utf-8")
        build(directory, check)
        git_trial(directory, ctx.env, "add", *files)
        git_trial(directory, ctx.env, "commit", "-qm", f"Add seam feature {index + 1}")
        return git_trial(directory, ctx.env, "rev-parse", "HEAD")

    with tempfile.TemporaryDirectory(prefix="seam-trial-") as temporary:
        directories = [Path(temporary) / str(index) for index in range(len(lanes))]
        with worker_worktrees(ctx, directories), ThreadPoolExecutor(max_workers=len(lanes)) as pool:
            commits = list(pool.map(create_lane, range(len(lanes)), directories))
            for commit in commits:
                git_trial(work, ctx.env, "merge", "--no-edit", commit)
    for _, check in lanes:
        build(work, check)
    measurements = seam_counts([(work / path).read_text(encoding="utf-8")
                                for files, _ in lanes for path in files])
    return measurements, measurements, PillarMetrics(pass_rate=1.0)

def measure_sace_seams(ctx, lanes):
    endpoint = ctx.sgp
    ref = endpoint.ref
    baseline = sace_call(endpoint, "head", {"ref": ref})["commit_id"]
    paths = {path for files, _ in lanes for path in files}

    def check_lane(check, **scope):
        executable, *args = check
        result = sace_call(endpoint, "run_tests", {
            "command": executable, "args": args, "projection": "delta", **scope,
        })
        if not result["passed"]:
            raise RuntimeError(f"seam feature check failed: {result.get('stderr', '')[-2000:]}")

    def land_lane(task):
        files, check = task
        operations = []
        for path, (header, declarations) in files.items():
            operations.append({"op": "create_container", "path": path,
                               "external_imports": header.splitlines(keepends=True)})
            operations.extend({"op": "create_symbol", "path": path, "body": body}
                              for body in declarations)
        tx = sace_call(endpoint, "begin_tx", {"ref": ref})["tx_id"]
        landed = False
        try:
            sace_call(endpoint, "stage_batch", {"tx_id": tx, "ops": operations})
            check_lane(check, tx_id=tx)
            sace_call(endpoint, "commit", {"tx_id": tx, "message": "Land seam feature"})
            landed = True
        finally:
            if not landed:
                sace_call(endpoint, "abort", {"tx_id": tx})

    def snapshot_counts():
        containers = sace_call(endpoint, "list_containers", {"ref": ref, "paths_only": True})
        present = sorted(paths & set(containers["containers"]))
        snapshot = sace_call(endpoint, "read_container", {
            "ref": ref, "paths": present, "bodies": True,
        })
        return seam_counts([source for container in snapshot["containers"]
                            for source in container["files"].values()])

    with ThreadPoolExecutor(max_workers=len(lanes)) as pool:
        list(pool.map(land_lane, lanes))
    before = snapshot_counts()
    diff = sace_call(endpoint, "diff_refs", {"from": baseline, "to": ref, "seam_signals": True})
    result = PillarMetrics()
    if diff["needs_consolidation"]:
        flagged = sorted({key for signal in diff["seam_signals"] for key in signal["symbol_ids"]})
        containers = sorted({key for signal in diff["seam_signals"] for key in signal["container_paths"]})
        prompt = (
            "You are the post-wave Consolidator. Address the "
            f"flagged helpers and dead exports on {ref} while preserving behavior. "
            "Touch only these symbols and their callers, in the flagged containers "
            "or necessary caller containers. Keep the three fixture tests intact. "
            f"Flagged symbol IDs: {', '.join(flagged)}. Flagged paths: {', '.join(containers)}."
        )
        if not ctx.runner.zero_instructions:
            prompt += " Use sgp test with impacted-only verification."
        response = run_agent(ctx, prompt)
        if not response.ok:
            raise RuntimeError("seam consolidation agent failed")
        result = response.metrics
    after = snapshot_counts()
    for _, check in lanes:
        check_lane(check, ref=ref)
    result.notes.append(
        f"Before consolidation, the wave had {len(diff['seam_signals'])} seam signals "
        f"and needs_consolidation={str(diff['needs_consolidation']).lower()}."
    )
    result.pass_rate = float(after[0] < before[0] and after[1] < before[1])
    return before, after, result
