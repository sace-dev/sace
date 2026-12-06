"""Command-line entry point for the pinned real-project benchmark matrix."""

from __future__ import annotations

import argparse
import csv
import itertools
import math
import subprocess
import tempfile
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from typing import TYPE_CHECKING, TypeVar

from .models import BenchmarkReport, BenchmarkRow, ClientKind, PillarId, PillarMetrics, RepoKind, TrackKind
from .runners import (
    ClientRunner, RunContext, boot_sace, collect_coordination, coordination_baseline, strip_instruction_files,
)
import sys
from .report import write_eval_doc, write_report
from dataclasses import dataclass, field, replace
from .judge import judge_client_for, mock_judge, run_blind_judge, write_blind_pair
from .runners import collect_run_metadata
from .hammer import run_hammer_suite
from .models import failure_summary, trial_failed
from .repos import REPOS, check_axum_openssl, copy_offline_repo, offline_env, prepare_offline_cache

if TYPE_CHECKING:
    from .pillars import PillarSpec

VALUE = TypeVar("VALUE")

DEFAULT_TRACKS = (TrackKind.WORKTREE, TrackKind.SACE_SGP)

DEFAULT_CLIENTS = (ClientKind.CLAUDE, ClientKind.CODEX)



WORKTREE_TRACKS = (TrackKind.WORKTREE, TrackKind.WORKTREE_SHARED_TARGET)



JUDGE_CHOICES = ("none", "auto", "claude", "codex")



# P3 has two scopes: P3A is the coordinated coding swarm, P3B the contended build ramp.
P3_SCOPES = {"P3A": "standard", "P3B": "stress"}



BOTH_P3_SCOPES = ("standard", "stress")





@dataclass(frozen=True)
class PresetStage:
    """One slice of a preset: a pillar selection plus option overrides."""

    pillars: str
    overrides: Mapping[str, object] = field(default_factory=dict)





@dataclass(frozen=True)
class Preset:
    description: str
    hardware_profile: str | None
    instance_type: str | None
    hammer_agents: tuple[int, ...]
    stages: tuple[PresetStage, ...]





def _phase2(description: str, profile: str, instance: str, stress: tuple[int, ...],
            swarm: tuple[int, ...]) -> Preset:
    judged = {"repeats": 3, "judge_client": "auto"}
    return Preset(description, profile, instance, (20, 50), (
        PresetStage("P8", {"agents": (1,)}),
        PresetStage("P3B", {"stress_agents": stress}),
        PresetStage("P1", {"agents": (1,), "zero_instructions": True, **judged}),
        PresetStage("P1", {"agents": (1,), "zero_instructions": False, **judged}),
        PresetStage("P3A", {"agents": swarm, **judged}),
    ))





PRESETS = {
    "phase2-small": _phase2("AWS Small c7id.2xlarge (8 vCPU / 16 GB)", "aws-small-c7id.2xlarge-8vcpu-16gb",
                            "c7id.2xlarge", (5, 10, 20), (5, 10)),
    "phase2-big": _phase2("AWS Big c7id.16xlarge (64 vCPU / 128 GB)", "aws-big-c7id.16xlarge-64vcpu-128gb",
                          "c7id.16xlarge", (5, 10, 20, 35, 50), (10, 20)),
    "phase3": Preset("Remaining pillars", None, None, (), (
        PresetStage("P2,P4,P5,P6,P7,P9,P10,P11,P12",
                    {"agents": (1,), "repeats": 3, "judge_client": "auto"}),
    )),
}

def _parse_csv(raw: str, convert: Callable[[str], VALUE]) -> tuple[VALUE, ...]:
    try:
        tokens = next(csv.reader([raw], strict=True))
        if not tokens or any(not item.strip() for item in tokens):
            raise ValueError("empty item")
        return tuple(dict.fromkeys(convert(item.strip()) for item in tokens))
    except (ValueError, csv.Error) as exc:
        raise argparse.ArgumentTypeError(f"invalid selection {raw!r}: {exc}") from exc

def _agent_counts(raw: str) -> tuple[int, ...]:
    counts = _parse_csv(raw, int)
    if min(counts) < 1:
        raise argparse.ArgumentTypeError("agent counts must be positive")
    return counts



def _positive_int(raw: str) -> int:
    try:
        value = int(raw)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(f"invalid count {raw!r}") from exc
    if value < 1:
        raise argparse.ArgumentTypeError("repeats must be positive")
    return value

def _codex_rates(raw: str) -> tuple[float, float, float]:
    try:
        uncached, cached, output = (float(value) for value in raw.split(","))
    except ValueError as exc:
        raise argparse.ArgumentTypeError("provide three USD-per-million-token rates") from exc
    if any(not math.isfinite(value) or value < 0 for value in (uncached, cached, output)):
        raise argparse.ArgumentTypeError("token rates must be finite and nonnegative")
    return uncached, cached, output


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prepare-repos", action="store_true", help="download, install, and check offline caches")
    parser.add_argument("--list-pillars", action="store_true")
    parser.add_argument("--pillars", default="all", help="comma-separated IDs, all, core, or swarm")
    parser.add_argument("--repos", type=lambda text: _parse_csv(text, RepoKind), default=tuple(RepoKind))
    parser.add_argument("--tracks", type=lambda text: _parse_csv(text, TrackKind), default=DEFAULT_TRACKS)
    parser.add_argument("--clients", type=lambda text: _parse_csv(text, ClientKind), default=DEFAULT_CLIENTS)
    parser.add_argument("--runner", choices=("live", "mock"), default="live")
    instructions = parser.add_mutually_exclusive_group()
    instructions.add_argument("--zero-instructions", dest="zero_instructions", action="store_true",
                              help="run SACE agents without instruction files or tool tutorials (default)")
    instructions.add_argument("--with-preamble", dest="zero_instructions", action="store_false",
                              help="enable the SACE scenario's tool hints and client instructions")
    parser.set_defaults(zero_instructions=True)
    parser.add_argument("--agents", type=_agent_counts, default=(2, 10, 20))
    parser.add_argument("--stress-agents", type=_agent_counts, default=(5, 10, 20, 35, 50))
    parser.add_argument("--out-dir", type=Path, default=Path("target/bench-12-pillars"))
    parser.add_argument("--cache-dir", type=Path, default=None, help="default: a repos cache under --out-dir")
    parser.add_argument("--claude-bin")
    parser.add_argument("--codex-bin")
    parser.add_argument("--claude-model")
    parser.add_argument("--codex-model")
    parser.add_argument("--codex-prices", type=_codex_rates, metavar="INPUT,CACHED,OUTPUT",
                        help="optional Codex USD per million tokens for each class")
    parser.add_argument("--repeats", type=_positive_int, default=1,
                        help="repeat the matrix N times, alternating track order "
                             "(odd: worktree first, even: SACE first)")
    parser.add_argument("--hardware-profile", default=None,
                        help="host label for the report, e.g. aws-small-8vcpu-16gb or aws-big-64vcpu-128gb")
    parser.add_argument("--judge-client", choices=JUDGE_CHOICES, default="none",
                        help="blind A/B diff judge; auto judges cross-family (Codex judges Claude "
                             "runs, Claude judges Codex runs). Blind pairs are always written.")
    parser.add_argument("--sace-server-bin")
    parser.add_argument("--rust-adapter-bin")
    parser.add_argument("--preset", choices=tuple(PRESETS),
                        help="run a staged AWS protocol: phase2-small (c7id.2xlarge), phase2-big "
                             "(c7id.16xlarge), or phase3 (remaining pillars). Presets set pillars, agent "
                             "counts, repeats, instruction modes, and judging per stage.")
    parser.add_argument("--hammer-agents", type=_agent_counts, default=None,
                        help="run sace-hammer at these virtual agent counts (phase2 presets: 20,50)")
    parser.add_argument("--hammer-duration-secs", type=_positive_int, default=60)
    parser.add_argument("--hammer-mode", default="mixed",
                        choices=("mixed", "fast-only", "commit-storm", "test-storm", "poison-commits"))
    parser.add_argument("--hammer-bin")
    parser.add_argument("--allow-stale-binaries", action="store_true",
                        help="skip stale-binary mtime and install-manifest checks before live trials")
    parser.add_argument("--export-eval-doc", type=Path, default=None, metavar="PATH",
                        help="also write a publishable Markdown evaluation (e.g. docs/evals/<name>.md)")
    return parser



def _p3_scopes(raw: str) -> tuple[str, ...]:
    """P3 scopes for a pillar selection: P3A only standard, P3B only stress, else both."""
    tokens = {token.strip().upper() for token in raw.split(",")}
    if tokens & {"ALL", "SWARM", "P3"}:
        return BOTH_P3_SCOPES
    return tuple(scope for token, scope in P3_SCOPES.items() if token in tokens) or BOTH_P3_SCOPES



def _select_pillars(raw: str, registry: Mapping[PillarId, PillarSpec]) -> tuple[PillarId, ...]:
    raw = ",".join("P3" if token.strip().upper() in P3_SCOPES else token for token in raw.split(","))
    selected = raw.strip().lower()
    if selected == "all":
        return tuple(pillar for pillar in PillarId if pillar in registry)
    if selected in ("core", "swarm"):
        return tuple(pillar for pillar in PillarId if pillar in registry and registry[pillar].group == selected)
    result = _parse_csv(raw.upper(), PillarId)
    if missing := [pillar.value for pillar in result if pillar not in registry]:
        raise argparse.ArgumentTypeError("unregistered pillars: " + ", ".join(missing))
    return result

def _trial(spec: PillarSpec, row: BenchmarkRow, options: argparse.Namespace, cache: Path) -> PillarMetrics:
    if options.runner == "mock":
        runner = ClientRunner(ClientKind.MOCK)
    elif row.client is ClientKind.CLAUDE:
        runner = ClientRunner(row.client, options.claude_bin, options.claude_model)
    elif row.client is ClientKind.CODEX:
        runner = ClientRunner(row.client, options.codex_bin, options.codex_model, options.codex_prices)
    else:
        runner = ClientRunner(row.client)
    runner = replace(runner, zero_instructions=options.zero_instructions)
    context = RunContext(row.pillar, row.repo, row.track, row.client, row.agents, runner, scope=row.scope,
                         repeat=row.repeat, artifact_dir=_artifact_dir(options, row))
    if runner.kind is ClientKind.MOCK:
        return spec.run(context)
    with tempfile.TemporaryDirectory(prefix=f"bench-{row.repo.value}-{row.pillar.value}-") as temporary:
        root = Path(temporary)
        context.workspace = copy_offline_repo(row.repo, cache, root / row.repo.value)
        context.env = offline_env(row.repo, cache)
        if row.track is TrackKind.SACE_SGP:
            if runner.zero_instructions:
                strip_instruction_files(context.workspace)
            context.agent_cwd = root / "client"
            context.agent_cwd.mkdir()
            with boot_sace(
                context.workspace, row.track, context.env, server_bin=options.sace_server_bin,
                rust_adapter_bin=options.rust_adapter_bin,
                adapter_idle_secs=2 if row.pillar is PillarId.P8 else 600,
                sace_config=REPOS[row.repo].sace_config,
                allow_stale=getattr(options, "allow_stale_binaries", False),
            ) as endpoint:
                context.sgp = endpoint
                baseline = coordination_baseline(endpoint)
                metrics = spec.run(context)
                collect_coordination(endpoint, baseline, metrics)
                return metrics
        return spec.run(context)





def record_failure(metrics: PillarMetrics) -> None:
    """Give every failed trial a non-empty reason; a silent 0/N is never reported."""
    if metrics.error is None and trial_failed(metrics) and not metrics.failure_reason:
        metrics.failure_reason = failure_summary(metrics)



def track_order(tracks: Sequence[TrackKind], repeat: int) -> list[TrackKind]:
    """Odd repeats run worktree tracks first; even repeats run SACE tracks first."""
    worktrees = [track for track in tracks if track in WORKTREE_TRACKS]
    sace = [track for track in tracks if track not in WORKTREE_TRACKS]
    return worktrees + sace if repeat % 2 else sace + worktrees



def group_name(row: BenchmarkRow) -> str:
    mode = "-preamble" if row.instruction_mode == "with_preamble" else ""
    return (f"{row.pillar.value}-{row.repo.value}-{row.client.value}-{row.scope}-"
            f"{row.agents}a-r{row.repeat}{mode}")



def _artifact_dir(options: argparse.Namespace, row: BenchmarkRow) -> Path:
    return options.out_dir / "artifacts" / group_name(row) / row.track.value



def _judge(options: argparse.Namespace, client: ClientKind) -> Callable[[str], str] | None:
    kind = judge_client_for(options.judge_client, client)
    if kind is None:
        return None
    if options.runner == "mock":
        return mock_judge
    if kind is ClientKind.CLAUDE:
        runner = ClientRunner(kind, options.claude_bin, options.claude_model)
    else:
        runner = ClientRunner(kind, options.codex_bin, options.codex_model, options.codex_prices)

    def judge(prompt: str) -> str:
        with tempfile.TemporaryDirectory(prefix="bench-judge-") as directory:
            response = runner.run(prompt, Path(directory), timeout_s=600)
        return response.text if response.ok else ""

    return judge



def review_group(options: argparse.Namespace, rows: Sequence[BenchmarkRow]) -> None:
    """Write blind worktree-vs-SACE diff pairs and optionally judge them."""
    patches: dict[TrackKind, str] = {}
    for row in rows:
        patch = _artifact_dir(options, row) / "agent.patch"
        if row.metrics.error is None and patch.is_file():
            patches[row.track] = patch.read_text(encoding="utf-8")
    baseline = next((track for track in WORKTREE_TRACKS if track in patches), None)
    if baseline is None:
        return
    from .pillars.core_pillars import review_task

    by_track = {row.track: row for row in rows}
    task = review_task(rows[0].pillar, rows[0].repo, rows[0].agents)
    judge = _judge(options, rows[0].client) if task is not None else None
    candidates = [track for track in TrackKind if track not in WORKTREE_TRACKS and track in patches]
    for index, track in enumerate(candidates, start=1):
        diffs = {baseline.value: patches[baseline], track.value: patches[track]}
        _, key = write_blind_pair(options.out_dir, f"{group_name(rows[0])}-pair{index}", diffs)
        if judge is None:
            continue
        verdicts = run_blind_judge(judge, task, diffs, key)
        for name, value in verdicts[track.value].items():
            setattr(by_track[track].metrics, name, value)
        # The baseline keeps the scores of its first judged pair.
        if by_track[baseline].metrics.judge_swap_agreement is None:
            for name, value in verdicts[baseline.value].items():
                setattr(by_track[baseline].metrics, name, value)



def _instruction_mode(options: argparse.Namespace) -> str:
    return "zero_instructions" if options.zero_instructions else "with_preamble"





def _collect_metadata(options: argparse.Namespace, repeats: int, orders: Sequence[Sequence[str]],
                      hardware_profile: str | None = None, preset: str | None = None):
    return collect_run_metadata(
        hardware_profile or getattr(options, "hardware_profile", None), repeats, orders,
        claude_bin=getattr(options, "claude_bin", None), codex_bin=getattr(options, "codex_bin", None),
        claude_model=getattr(options, "claude_model", None), codex_model=getattr(options, "codex_model", None),
        mock=getattr(options, "runner", "live") == "mock", preset=preset,
    )



def run_matrix(options: argparse.Namespace, pillars: Sequence[PillarId],
               registry: Mapping[PillarId, PillarSpec], cache: Path, *,
               collect_metadata: bool = True) -> BenchmarkReport:
    from .pillars import pillar_needs_llm

    report = BenchmarkReport(synthetic=options.runner == "mock", zero_instructions=options.zero_instructions)
    repeats = getattr(options, "repeats", 1)
    p3_scopes = getattr(options, "p3_scopes", BOTH_P3_SCOPES)
    mode = _instruction_mode(options)
    orders: list[list[str]] = []
    for repeat in range(1, repeats + 1):
        order = track_order(options.tracks, repeat)
        orders.append([track.value for track in order])
        for pillar, repo, client in itertools.product(pillars, options.repos, options.clients):
            scopes = [("standard", options.agents)]
            if pillar is PillarId.P3:
                scopes = [(scope, counts) for scope, counts in (
                    ("standard", options.agents), ("stress", options.stress_agents),
                ) if scope in p3_scopes]
            # A scripted, LLM-free scenario measures no client, so it runs once per
            # (repo, track, repeat) under the first selected client, not once per client.
            scopes = [(scope, counts) for scope, counts in scopes
                      if client is options.clients[0] or pillar_needs_llm(registry[pillar], scope)]
            for scope, counts in scopes:
                for count in counts:
                    group: list[BenchmarkRow] = []
                    for track in order:
                        if track is TrackKind.WORKTREE_SHARED_TARGET and not (
                            repo is RepoKind.AXUM and scope == "stress"
                        ):
                            continue
                        row = BenchmarkRow(pillar, repo, track, client, count, PillarMetrics(), scope, repeat, mode)
                        try:
                            row.metrics = _trial(registry[pillar], row, options, cache)
                        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
                            message = str(exc)
                            if report.synthetic:
                                raise
                            row.metrics.error = message or f"{type(exc).__name__} without a message"
                        record_failure(row.metrics)
                        report.rows.append(row)
                        group.append(row)
                    if group:
                        review_group(options, group)
    if collect_metadata:
        report.metadata = _collect_metadata(options, repeats, orders)
    return report





def run_preset(options: argparse.Namespace, registry: Mapping[PillarId, PillarSpec],
               cache: Path) -> BenchmarkReport:
    """Run every stage of a preset into one report, then sace-hammer and host metadata."""
    preset = PRESETS[options.preset]
    report = BenchmarkReport(synthetic=options.runner == "mock")
    for stage in preset.stages:
        stage_options = argparse.Namespace(**{**vars(options), **stage.overrides})
        stage_options.p3_scopes = _p3_scopes(stage.pillars)
        print(f"[{options.preset}] {stage.pillars} "
              f"({_instruction_mode(stage_options).replace('_', ' ')}, {stage_options.repeats} repeat(s))",
              file=sys.stderr)
        part = run_matrix(stage_options, _select_pillars(stage.pillars, registry), registry, cache,
                          collect_metadata=False)
        report.rows += part.rows
    report.zero_instructions = all(row.instruction_mode != "with_preamble" for row in report.rows)
    repeats = max((row.repeat for row in report.rows), default=1)
    orders = [[track.value for track in track_order(options.tracks, repeat)] for repeat in range(1, repeats + 1)]
    hammer_agents = options.hammer_agents if options.hammer_agents is not None else preset.hammer_agents
    if hammer_agents:
        report.hammer_results = _run_hammer(options, hammer_agents)
    report.metadata = _collect_metadata(options, repeats, orders, preset.hardware_profile, options.preset)
    detected = report.metadata.instance_type
    if options.runner == "live" and preset.instance_type and detected != preset.instance_type:
        print(f"warning: preset {options.preset} expects {preset.instance_type}, "
              f"but this host reports {detected or 'no EC2 instance type'}", file=sys.stderr)
    return report





def _run_hammer(options: argparse.Namespace, agents: Sequence[int]) -> list[dict[str, object]]:
    return run_hammer_suite(
        agents, mock=options.runner == "mock", hammer_bin=options.hammer_bin,
        server_bin=options.sace_server_bin, rust_adapter_bin=options.rust_adapter_bin,
        duration_s=options.hammer_duration_secs, mode=options.hammer_mode,
        allow_stale=getattr(options, "allow_stale_binaries", False),
    )

def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    options = parser.parse_args(argv)
    cache = options.cache_dir or options.out_dir / "repos"
    if options.prepare_repos:
        for repo in options.repos:
            print(f"{repo.value} cache {prepare_offline_cache(repo, cache)}")
        return 0
    from .pillars import REGISTRY

    if options.list_pillars:
        for pillar in PillarId:
            if pillar in REGISTRY:
                spec = REGISTRY[pillar]
                print(f"{pillar.value}\t{spec.group}\t{spec.title}")
        return 0
    if options.runner == "live" and ClientKind.MOCK in options.clients:
        parser.error("--clients mock requires --runner mock")
    if options.runner == "live" and RepoKind.AXUM in options.repos and any(
        track not in WORKTREE_TRACKS for track in options.tracks
    ):
        check_axum_openssl()
    if options.preset:
        report = run_preset(options, REGISTRY, cache)
    else:
        try:
            pillars = _select_pillars(options.pillars, REGISTRY)
        except argparse.ArgumentTypeError as exc:
            parser.error(str(exc))
        if not pillars:
            parser.error("no matching pillars")
        options.p3_scopes = _p3_scopes(options.pillars)
        report = run_matrix(options, pillars, REGISTRY, cache)
        if options.hammer_agents:
            report.hammer_results = _run_hammer(options, options.hammer_agents)
    if not report.rows:
        parser.error("no applicable trials for the selected tracks and repositories")
    titles = {key: spec.title for key, spec in REGISTRY.items()}
    paths = write_report(report, options.out_dir, titles)
    if options.export_eval_doc is not None:
        paths = (*paths, write_eval_doc(report, options.export_eval_doc, titles, paths[0]))
    for path in paths:
        print(path)
    failed_hammer = any(result.get("error") for result in report.hammer_results)
    return int(failed_hammer or any(row.metrics.error is not None for row in report.rows))
