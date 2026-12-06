#!/usr/bin/env python3
"""End-to-end LLM-agent A/B eval: N agents on files + git worktrees vs. N agents on SACE via SGP.

For each selected track (`worktree`, `sace`) and each task, the harness prepares a fixture
workspace, starts a resource sampler, runs N concurrent agent sessions (real `claude -p
--output-format stream-json` or a deterministic mock), parses every transcript into token / tool /
cost telemetry, integrates the result (merge worktree branches / count SACE commits), verifies it
with the task's check command and writes a JSON + Markdown report comparing the tracks.

Usage:
  python3 scripts/ab_agent_eval.py --runner mock --agents 3            # free, no model calls
  python3 scripts/ab_agent_eval.py --list-tasks
  python3 scripts/ab_agent_eval.py --runner claude --model claude-opus-5-5 --agents 4 \
      --tracks worktree,sace --sace-url http://127.0.0.1:7878 --sace-token-file ~/.sace/token

`--runner claude` spends real money; start with `--runner mock`. Stdlib only. Exits 0 when every
track passed every task with every agent succeeding, 1 otherwise, 2 on usage errors.

Wave-2 module contract (`scripts/ab_eval/`, all types from `ab_eval.models`):
  fixtures.load_tasks(names: list[str] | None) -> list[TaskSpec]        (None = all tasks)
  fixtures.prepare_track(track, task, config, work_dir: Path) -> TrackWorkspace
  fixtures.finalize_track(workspace, task, config) -> dict  ("commits" / "conflicts" / "retries")
  fixtures.verify_task(workspace, task, config) -> bool
  fixtures.teardown_track(workspace, config) -> None
  runners.run_agent(config, workspace, task, agent_index: int) -> RunnerOutput
  stream_parser.parse_stream(lines, *, agent_id, track, task_id, model, fast_mode)
      -> AgentTelemetry
  sampler.ResourceSampler(disk_paths: list[Path], interval_s: float, metrics_url: str | None)
      .start(); .stop() -> list[ResourceSample]; .overhead_cpu_s: float
  report.build_comparisons(tracks: list[TrackResult]) -> list[EvalComparison]
  report.write_report(report: RunReport, out_dir: Path) -> list[Path]
  report.render_markdown(report: RunReport) -> str
"""
from __future__ import annotations
import argparse
import importlib
import json
import math
import os
import platform
import resource
import statistics
import subprocess
import shutil
import sys
import tempfile
import threading
import time
import traceback
import uuid
from datetime import datetime, timezone
from pathlib import Path
from types import SimpleNamespace
from ab_eval import pricing
from ab_eval.models import ALL_TRACKS, RUNNERS, SACE_TOOL_PROFILES, AgentTelemetry, EvalConfig, PhaseTimings, RunReport, TaskSpec, TrackResult, TrackWorkspace


ROOT = Path(__file__).resolve().parent.parent


DEFAULT_OUT_DIR = ROOT / "target" / "ab-eval"


WAVE2_MODULES = ("fixtures", "runners", "stream_parser", "sampler", "report")


class EvalError(RuntimeError):
    """A harness failure that makes the run meaningless (missing module, broken fixture)."""


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def split_csv(value: str | None) -> list[str]:
    return [part.strip() for part in (value or "").split(",") if part.strip()]


def rusage_cpu_s() -> float:
    """CPU-seconds of this process plus every reaped child (agent CLIs, git, servers)."""
    total = 0.0
    for who in (resource.RUSAGE_SELF, resource.RUSAGE_CHILDREN):
        ru = resource.getrusage(who)
        total += ru.ru_utime + ru.ru_stime
    return total


def load_components() -> SimpleNamespace:
    """Import the Wave-2 modules; a missing one is an EvalError naming it."""
    modules: dict[str, object] = {}
    missing: list[str] = []
    for name in WAVE2_MODULES:
        try:
            modules[name] = importlib.import_module(f"ab_eval.{name}")
        except ModuleNotFoundError as e:
            if e.name != f"ab_eval.{name}":
                raise
            missing.append(name)
    if missing:
        raise EvalError("missing harness module(s): "
                        + ", ".join(f"scripts/ab_eval/{m}.py" for m in missing))
    return SimpleNamespace(**modules)


def run_agent_once(comp: SimpleNamespace, config: EvalConfig, workspace: TrackWorkspace,
                   task: TaskSpec, agent_index: int) -> AgentTelemetry:
    """Run one agent session and parse its transcript. Never raises: a failure becomes an
    error telemetry row so one broken agent cannot sink the whole track."""
    agent_id = f"{workspace.track}-{task.task_id}-a{agent_index}"
    t0 = time.monotonic()
    try:
        out = comp.runners.run_agent(config, workspace, task, agent_index)
        tel = comp.stream_parser.parse_stream(
            out.stdout_lines, agent_id=agent_id, track=workspace.track, task_id=task.task_id,
            model=config.model, fast_mode=config.fast_mode)
        tel.exit_code = out.exit_code
        if out.timed_out:
            tel.is_error = True
            tel.error = tel.error or f"timed out after {out.wall_s:.0f} s"
        elif out.exit_code not in (0, None) and not tel.error:
            tel.is_error = True
            tel.error = f"exit {out.exit_code}: {out.stderr[-500:]}"
    except Exception as e:  # noqa: BLE001 - recorded as telemetry, see docstring
        tel = AgentTelemetry(agent_id=agent_id, track=workspace.track, task_id=task.task_id,
                             model=config.model, fast_mode=config.fast_mode, is_error=True,
                             error=f"{type(e).__name__}: {e}")
    tel.wall_s = round(time.monotonic() - t0, 3)
    if tel.success is None:
        tel.success = tel.exit_code == 0 and not tel.is_error
    if tel.estimated_cost_usd is None:
        try:
            tel.estimated_cost_usd = pricing.estimate_cost_usd(
                tel.model or config.model, tel.input_tokens, tel.output_tokens,
                tel.cache_read_input_tokens, tel.cache_creation_input_tokens,
                cache_creation_1h_tokens=tel.cache_creation_1h_input_tokens,
                fast_mode=tel.fast_mode)
        except (KeyError, ValueError):
            pass
    return tel


def run_agents(comp: SimpleNamespace, config: EvalConfig, workspace: TrackWorkspace,
               task: TaskSpec) -> list[AgentTelemetry]:
    """Run `config.agents` sessions on `task` concurrently (one thread each)."""
    results: list[AgentTelemetry | None] = [None] * config.agents

    def worker(i: int) -> None:
        results[i] = run_agent_once(comp, config, workspace, task, i)

    threads = [threading.Thread(target=worker, args=(i,), name=f"agent-{i}")
               for i in range(config.agents)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return [r for r in results if r is not None]


def run_track(comp: SimpleNamespace, track: str, tasks: list[TaskSpec], config: EvalConfig,
              work_root: Path) -> TrackResult:
    """Every task of one track: prepare, sample, run agents, integrate, verify, tear down.
    A task that raises is recorded as failed (and in `error`); the remaining tasks still run."""
    result = TrackResult(track=track, model=config.model, fast_mode=config.fast_mode)
    cpu0, t0 = rusage_cpu_s(), time.monotonic()
    sampler_overhead = 0.0
    for task in tasks:
        print(f"[ab-eval] {track}: {task.task_id} x {config.agents} agents ...",
              file=sys.stderr, flush=True)
        workspace: TrackWorkspace | None = None
        sampler = None
        timing = PhaseTimings()
        result.phase_timings[task.task_id] = timing
        task_start = time.monotonic()
        try:
            workspace = comp.fixtures.prepare_track(track, task, config,
                                                    work_root / track / task.task_id)
            timing.setup_s = time.monotonic() - task_start
            sampler = comp.sampler.ResourceSampler(
                list(workspace.disk_paths), interval_s=config.sample_interval_s,
                metrics_url=workspace.sace_metrics_url)
            sampler.start()
            agents_start = time.monotonic()
            agents = run_agents(comp, config, workspace, task)
            timing.agents_s = time.monotonic() - agents_start
            durations = sorted(agent.wall_s * 1000 for agent in agents)
            if durations:
                timing.agent_p50_ms = statistics.median(durations)
                timing.agent_p95_ms = durations[math.ceil(len(durations) * 0.95) - 1]
            result.agents.extend(agents)
            integration_start = time.monotonic()
            stats = comp.fixtures.finalize_track(workspace, task, config) or {}
            timing.integration_s = time.monotonic() - integration_start
            result.commits += int(stats.get("commits", 0))
            result.conflicts += int(stats.get("conflicts", 0))
            result.retries += int(stats.get("retries", 0))
            result.wasted_turns += int(stats.get("wasted_turns", 0))
            result.agents.extend(workspace.extra.get("resolver_agents", []))
            result.notes.extend(workspace.extra.get("notes", []))
            verification_start = time.monotonic()
            try:
                passed = bool(comp.fixtures.verify_task(workspace, task, config))
            finally:
                verification_end = time.monotonic()
                timing.compile_and_test_s = verification_end - verification_start
            result.task_results[task.task_id] = passed
            if passed:
                timing.total_to_green_s = verification_end - task_start
            if "oracle_verdict" in workspace.extra:
                result.oracle_verdicts[task.task_id] = workspace.extra["oracle_verdict"]
            if track == "sace" and config.runner != "mock":
                comp.runners.record_coordination(
                    result, task.task_id, comp.fixtures.sace_client(workspace),
                    workspace.extra["ref"], workspace.extra["base_commit"], agents,
                    Path(workspace.extra["work_dir"]), config,
                    workspace.extra["telemetry_since_ms"])
        except Exception as e:  # noqa: BLE001 - recorded on the track, the run continues
            result.task_results[task.task_id] = False
            message = f"{task.task_id}: {type(e).__name__}: {e}"
            result.error = message if result.error is None else f"{result.error}; {message}"
            traceback.print_exc(file=sys.stderr)
        finally:
            # Stop sampling before teardown so deleted workspaces do not skew disk numbers.
            if sampler is not None:
                result.samples.extend(sampler.stop() or [])
                sampler_overhead += float(getattr(sampler, "overhead_cpu_s", 0.0))
            if workspace is not None and not config.keep:
                try:
                    comp.fixtures.teardown_track(workspace, config)
                except Exception as e:  # noqa: BLE001 - teardown must not hide results
                    result.notes.append(f"teardown {task.task_id}: {type(e).__name__}: {e}")
    result.wall_s = round(time.monotonic() - t0, 3)
    result.cpu_s = round(max(rusage_cpu_s() - cpu0 - sampler_overhead, 0.0), 3)
    return result


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--runner", choices=RUNNERS, default="mock",
                        help="claude = real `claude -p` sessions (costs money); "
                             "mock = deterministic synthetic transcripts (default)")
    parser.add_argument("--model", default="claude-opus-5-5",
                        help="model id or alias passed to the agent CLI (default claude-opus-5-5)")
    parser.add_argument("--fast-mode", action="store_true",
                        help="run agents in fast mode (Claude Opus 5.5 only, 2x price)")
    parser.add_argument("--agents", type=int, default=2,
                        help="concurrent agents per task and track (default 2)")
    parser.add_argument("--tasks", default=None,
                        help="comma-separated task ids (default: all; see --list-tasks)")
    parser.add_argument("--tracks", default=",".join(ALL_TRACKS),
                        help=f"comma-separated subset of {','.join(ALL_TRACKS)} (default both)")
    parser.add_argument("--worktree-resolver", action=argparse.BooleanOptionalAction, default=True,
                        help="run a Claude session on worktree merge conflicts (ignored by mock)")
    parser.add_argument("--sace-mode", choices=("sgp-cli",), default="sgp-cli")
    parser.add_argument("--sgp-bin", default="sgp", help="direct SGP CLI executable")
    parser.add_argument("--oracle-dir", type=Path,
                        help="directory of held-out <task_id>.json manifests")
    parser.add_argument("--git-sha", default=os.environ.get("GIT_SHA"))
    parser.add_argument("--instance-type", default=os.environ.get("INSTANCE_TYPE"))
    parser.add_argument("--sace-tool-profile", choices=SACE_TOOL_PROFILES, default="core",
                        help="SACE tool profile for the benchmark configuration")
    instructions = parser.add_mutually_exclusive_group()
    instructions.add_argument("--zero-instructions", action="store_true",
                              help="strip instruction files and skip workflow preambles")
    instructions.add_argument("--with-preamble", dest="zero_instructions", action="store_false",
                              help="use workflow preambles and normal Claude settings (default)")
    parser.set_defaults(zero_instructions=False)
    parser.add_argument("--sace-url", default=os.environ.get("SACE_URL"),
                        help="SACE server or repo endpoint for Track B (env SACE_URL)")
    parser.add_argument("--sace-token-file", default=os.environ.get("SACE_TOKEN_FILE"),
                        help="file holding the SACE bearer token (env SACE_TOKEN_FILE)")
    parser.add_argument("--sace-metrics-file", type=Path,
                        help="read a live SACE server's agent-metrics.jsonl")
    parser.add_argument("--out-dir", default=str(DEFAULT_OUT_DIR),
                        help="reports land in <out-dir>/<run-id>/ (default target/ab-eval)")
    parser.add_argument("--claude-bin", default="claude", help="Claude Code CLI executable")
    parser.add_argument("--sample-interval", type=float, default=1.0,
                        help="resource sampler period in seconds (default 1)")
    parser.add_argument("--timeout-s", type=float, default=None,
                        help="per-agent timeout override (default: each task's own)")
    parser.add_argument("--work-dir", default=None,
                        help="workspace root (default: a fresh temp dir, removed on success)")
    parser.add_argument("--keep", action="store_true", help="keep workspaces after the run")
    parser.add_argument("--list-tasks", action="store_true", help="print the tasks and exit")
    return parser


def config_from_args(args: argparse.Namespace, parser: argparse.ArgumentParser) -> EvalConfig:
    tracks = split_csv(args.tracks)
    if not tracks or any(t not in ALL_TRACKS for t in tracks):
        parser.error(f"--tracks takes a comma-separated subset of {','.join(ALL_TRACKS)}")
    if len(set(tracks)) != len(tracks):
        parser.error("--tracks lists a track twice")
    if args.agents < 1:
        parser.error("--agents must be >= 1")
    if args.sample_interval <= 0:
        parser.error("--sample-interval must be > 0")
    try:
        model_pricing = pricing.get_pricing(args.model)
    except KeyError as e:
        print(f"warning: {e.args[0]}; only transcript-reported costs will be shown",
              file=sys.stderr)
        model_pricing = None
    if args.fast_mode and model_pricing is not None and not model_pricing.supports_fast_mode:
        parser.error(f"--fast-mode: {args.model} has no fast mode "
                     f"(available on: {', '.join(pricing.fast_mode_models())})")
    token_file = Path(args.sace_token_file).expanduser() if args.sace_token_file else None
    if token_file is not None and not token_file.is_file():
        parser.error(f"--sace-token-file {token_file} is not a file")
    return EvalConfig(
        runner=args.runner, model=args.model, fast_mode=args.fast_mode, agents=args.agents,
        tasks=split_csv(args.tasks) or None, tracks=tracks,
        sace_tool_profile=args.sace_tool_profile, sace_url=args.sace_url,
        sace_token_file=token_file, out_dir=Path(args.out_dir), claude_bin=args.claude_bin,
        sample_interval_s=args.sample_interval, timeout_s=args.timeout_s, keep=args.keep,
        worktree_resolver=args.worktree_resolver, zero_instructions=args.zero_instructions,
        sace_metrics_file=args.sace_metrics_file, sace_mode=args.sace_mode,
        sgp_bin=args.sgp_bin, oracle_dir=args.oracle_dir, git_sha=args.git_sha,
        instance_type=args.instance_type)


def load_oracle_manifests(tasks: list[TaskSpec], directory: Path) -> list[TaskSpec]:
    fields = {"oracle_files", "oracle_command", "p2p_command", "reference_files"}
    configured = []
    for task in tasks:
        manifest = directory / f"{task.task_id}.json"
        data = json.loads(manifest.read_text(encoding="utf-8"))
        if not isinstance(data, dict) or not data or data.keys() - fields:
            raise ValueError(f"{manifest}: expected only held-out oracle fields")
        configured.append(TaskSpec.from_dict(dict(task.to_dict(), **data)))
    return configured


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    config = config_from_args(args, parser)
    try:
        comp = load_components()
        tasks = comp.fixtures.load_tasks(config.tasks)
    except (EvalError, KeyError, ValueError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    if args.list_tasks:
        for task in tasks:
            print(f"{task.task_id}\t{task.title}")
        return 0
    if not tasks:
        print("error: no tasks selected", file=sys.stderr)
        return 2

    preflight = {}
    try:
        if config.oracle_dir is not None:
            tasks = load_oracle_manifests(tasks, config.oracle_dir)
        if config.verify_preflight:
            for task in tasks:
                if task.has_oracle:
                    expanded = TaskSpec.from_dict(dict(
                        comp.runners.fixture_task(task, config).to_dict(),
                        oracle_command=[part.replace("{agents}", str(config.agents))
                                        for part in task.oracle_command],
                        p2p_command=[part.replace("{agents}", str(config.agents))
                                     for part in task.p2p_command]))
                    preflight[task.task_id] = comp.runners.preflight_validate_oracle(expanded)
                    if not preflight[task.task_id]["passed"]:
                        raise EvalError(f"{task.task_id}: oracle preflight failed {preflight[task.task_id]}")
    except (OSError, RuntimeError, TypeError, ValueError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    if config.git_sha is None:
        try:
            sha = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT,
                                 capture_output=True, text=True, timeout=5)
            config.git_sha = sha.stdout.strip() if sha.returncode == 0 else None
        except (OSError, subprocess.TimeoutExpired):
            pass

    run_id = time.strftime("%Y%m%d-%H%M%S") + "-" + uuid.uuid4().hex[:6]
    out_dir = Path(config.out_dir) / run_id
    work_root = (Path(args.work_dir) if args.work_dir
                 else Path(tempfile.mkdtemp(prefix="sace-ab-eval-")))
    report = RunReport(run_id=run_id, config=config, started_at=utc_now(),
                       platform=f"{sys.platform} {platform.machine()}", tasks=tasks,
                       oracle_preflight=preflight)
    print(f"[ab-eval] run {run_id}: runner={config.runner} model={config.model} "
          f"fast_mode={config.fast_mode} agents={config.agents} tracks={config.tracks}",
          file=sys.stderr, flush=True)
    for track in config.tracks:
        track_result = run_track(comp, track, tasks, config, work_root)
        report.tracks.append(track_result)
        s = track_result.summary()
        print(f"[ab-eval] {track}: {s['tasks_passed']}/{s['tasks_total']} tasks, "
              f"{s['agents_ok']}/{s['agents_total']} agents ok, {s['wall_s']} s wall, "
              f"cost ${s['cost_usd']}", file=sys.stderr, flush=True)
    report.comparisons = list(comp.report.build_comparisons(report.tracks))
    report.finished_at = utc_now()
    out_dir.mkdir(parents=True, exist_ok=True)
    for path in comp.report.write_report(report, out_dir):
        print(f"[ab-eval] wrote {path}", file=sys.stderr)
    print(comp.report.render_markdown(report))

    ok = all(t.error is None and t.tasks_total > 0 and t.tasks_passed == t.tasks_total
             and all(a.success for a in t.agents) for t in report.tracks)
    if ok and not config.keep and not args.work_dir:
        shutil.rmtree(work_root, ignore_errors=True)
    else:
        print(f"[ab-eval] workspaces kept at {work_root}", file=sys.stderr)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
