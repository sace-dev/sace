"""Shared data contract of the A/B LLM-agent eval harness (issue #37).

Every module (fixtures, runners, stream_parser, sampler, report) and the CLI exchange these
dataclasses. All of them serialize with `to_dict()` (JSON-safe) and the persisted ones load back
with `from_dict()`, ignoring unknown keys so older reports stay readable. Stdlib only.
"""
from __future__ import annotations
import dataclasses
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any


SCHEMA_VERSION = 1


TRACK_WORKTREE = "worktree"


TRACK_SACE = "sace"


ALL_TRACKS = (TRACK_WORKTREE, TRACK_SACE)


RUNNERS = ("claude", "mock")


SACE_TOOL_PROFILES = ("core", "full", "minimal", "sgp")


# (metric key of TrackResult.summary(), lower_is_better) compared between tracks, in report order.
COMPARED_METRICS: tuple[tuple[str, bool], ...] = (
    ("success_rate", False),
    ("tasks_passed", False),
    ("agents_ok", False),
    ("wall_s", True),
    ("total_to_green_s", True),
    ("setup_s", True),
    ("agents_s", True),
    ("integration_s", True),
    ("compile_and_test_s", True),
    ("cpu_s", True),
    ("cost_usd", True),
    ("total_tokens", True),
    ("input_tokens", True),
    ("output_tokens", True),
    ("cache_read_input_tokens", True),
    ("cache_creation_input_tokens", True),
    ("num_turns", True),
    ("tool_calls", True),
    ("tool_errors", True),
    ("conflicts", True),
    ("retries", True),
    ("peak_rss_mb", True),
    ("peak_cpu_pct", True),
    ("peak_mem_pressure_pct", True),
    ("peak_disk_mb", True),
)


def to_jsonable(value: Any) -> Any:
    """Recursively convert dataclasses (via their `to_dict`), Paths, tuples and sets into
    JSON-safe values."""
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        to_dict = getattr(value, "to_dict", None)
        return to_dict() if callable(to_dict) else _fields_dict(value)
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, dict):
        return {str(k): to_jsonable(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [to_jsonable(v) for v in value]
    if isinstance(value, (set, frozenset)):
        return sorted((to_jsonable(v) for v in value), key=str)
    return value


def _fields_dict(obj: Any) -> dict[str, Any]:
    """Field-by-field JSON conversion of one dataclass instance (no `to_dict` recursion)."""
    return {f.name: to_jsonable(getattr(obj, f.name)) for f in dataclasses.fields(obj)}


def _known_fields(cls: type, data: dict[str, Any]) -> dict[str, Any]:
    """The keys of `data` that are init fields of dataclass `cls` (forward compatible loads)."""
    names = {f.name for f in dataclasses.fields(cls) if f.init}
    return {k: v for k, v in data.items() if k in names}


@dataclass
class TaskSpec:
    """One coding task that every agent of a track is asked to complete.

    `files` seeds the fixture repo (relative path -> content); `check_command` (argv, run in the
    integrated result) decides pass/fail; `{agent_index}` in `prompt` is filled per agent so N
    concurrent agents can get distinct-but-overlapping edits.
    """

    task_id: str
    title: str
    prompt: str
    files: dict[str, str] = field(default_factory=dict)
    check_command: list[str] = field(default_factory=list)
    timeout_s: float = 900.0
    max_turns: int = 40
    tags: list[str] = field(default_factory=list)

    oracle_files: dict[str, str] = field(default_factory=dict)
    oracle_command: list[str] = field(default_factory=list)
    p2p_command: list[str] = field(default_factory=list)
    reference_files: dict[str, str] = field(default_factory=dict)

    @property
    def has_oracle(self) -> bool:
        return bool(self.oracle_files or self.oracle_command or self.p2p_command
                    or self.reference_files)

    def prompt_for(self, agent_index: int) -> str:
        return self.prompt.replace("{agent_index}", str(agent_index))

    def to_dict(self) -> dict[str, Any]:
        return _fields_dict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> TaskSpec:
        return cls(**_known_fields(cls, data))


@dataclass
class EvalConfig:
    """Everything the CLI resolved from its flags; handed to fixtures and runners."""

    runner: str = "mock"
    model: str = "claude-opus-5-5"
    fast_mode: bool = False
    agents: int = 2
    tasks: list[str] | None = None
    tracks: list[str] = field(default_factory=lambda: list(ALL_TRACKS))
    sace_tool_profile: str = "core"
    sace_url: str | None = None
    sace_token_file: Path | None = None
    out_dir: Path = Path("target/ab-eval")
    claude_bin: str = "claude"
    sample_interval_s: float = 1.0
    # Per-agent timeout override; None uses each TaskSpec.timeout_s.
    timeout_s: float | None = None
    keep: bool = False
    worktree_resolver: bool = True
    zero_instructions: bool = False
    sace_metrics_file: Path | None = None
    sace_mode: str = "sgp-cli"
    sgp_bin: str = "sgp"
    oracle_dir: Path | None = None
    verify_preflight: bool = True
    git_sha: str | None = None
    instance_type: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return _fields_dict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> EvalConfig:
        kwargs = _known_fields(cls, data)
        if kwargs.get("oracle_dir") is not None:
            kwargs["oracle_dir"] = Path(kwargs["oracle_dir"])
        return cls(**kwargs)


@dataclass
class TrackWorkspace:
    """Where one (track, task) runs. Built by `fixtures.prepare_track`, read by runners and the
    sampler, torn down by `fixtures.teardown_track`."""

    track: str
    task_id: str
    root: Path
    # One working directory per agent (worktrees); empty when every agent shares `root` (SACE).
    agent_dirs: list[Path] = field(default_factory=list)
    # Directories whose disk usage the sampler tracks.
    disk_paths: list[Path] = field(default_factory=list)
    sace_url: str | None = None
    sace_token_file: Path | None = None
    sace_metrics_url: str | None = None
    env: dict[str, str] = field(default_factory=dict)
    extra: dict[str, Any] = field(default_factory=dict)

    def agent_dir(self, agent_index: int) -> Path:
        """Working directory of agent `agent_index` (`root` when agents share it)."""
        if 0 <= agent_index < len(self.agent_dirs):
            return self.agent_dirs[agent_index]
        return self.root

    def to_dict(self) -> dict[str, Any]:
        return _fields_dict(self)


@dataclass
class RunnerOutput:
    """Raw result of one agent process, returned by `runners.run_agent`."""

    exit_code: int | None
    # Claude Code `--output-format stream-json` lines (or the mock runner's equivalent).
    stdout_lines: list[str] = field(default_factory=list)
    stderr: str = ""
    wall_s: float = 0.0
    timed_out: bool = False

    def to_dict(self) -> dict[str, Any]:
        return _fields_dict(self)


@dataclass
class AgentTelemetry:
    """What one agent session did and cost, parsed from its stream-json transcript.

    Token fields mirror the Messages API `usage` object summed over the session;
    `cache_creation_1h_input_tokens` is the 1-hour-TTL subset of `cache_creation_input_tokens`.
    `reported_cost_usd` is the transcript's own `total_cost_usd`; `estimated_cost_usd` comes from
    `pricing.estimate_cost_usd`.
    """

    agent_id: str
    track: str
    task_id: str
    model: str = ""
    fast_mode: bool = False
    session_id: str | None = None
    exit_code: int | None = None
    success: bool | None = None
    is_error: bool = False
    error: str | None = None
    wall_s: float = 0.0
    duration_api_ms: float | None = None
    num_turns: int = 0
    input_tokens: int = 0
    output_tokens: int = 0
    cache_read_input_tokens: int = 0
    cache_creation_input_tokens: int = 0
    cache_creation_1h_input_tokens: int = 0
    # Tool name -> call count (e.g. {"Edit": 3, "sgp edit": 2}).
    tool_calls: dict[str, int] = field(default_factory=dict)
    tool_errors: int = 0
    reported_cost_usd: float | None = None
    estimated_cost_usd: float | None = None
    result_text: str = ""
    tool_search_calls: int | None = None
    first_try_valid_call_rate: float | None = None

    @property
    def total_tool_calls(self) -> int:
        return sum(self.tool_calls.values())

    @property
    def total_tokens(self) -> int:
        return (self.input_tokens + self.output_tokens + self.cache_read_input_tokens
                + self.cache_creation_input_tokens)

    @property
    def cost_usd(self) -> float | None:
        """The transcript's reported cost when present, else the estimate."""
        if self.reported_cost_usd is not None:
            return self.reported_cost_usd
        return self.estimated_cost_usd

    def to_dict(self) -> dict[str, Any]:
        out = _fields_dict(self)
        out.update(total_tool_calls=self.total_tool_calls, total_tokens=self.total_tokens,
                   cost_usd=self.cost_usd)
        for key in ("tool_search_calls", "first_try_valid_call_rate"):
            if out[key] is None:
                del out[key]
        return out

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> AgentTelemetry:
        return cls(**_known_fields(cls, data))


@dataclass
class ResourceSample:
    """One sampler tick over the eval process tree (columns of worktree_vs_sace_bench.py)."""

    t_s: float
    rss_mb: float = 0.0
    cpu_pct: float | None = None
    tree_cpu_s: float = 0.0
    procs: int = 0
    mem_pressure_pct: float | None = None
    disk_mb: float = 0.0
    server_rss_mb: float | None = None
    server_cpu_s: float | None = None

    def to_dict(self) -> dict[str, Any]:
        return _fields_dict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> ResourceSample:
        return cls(**_known_fields(cls, data))

@dataclass
class CoordinationSummary:
    """Per-task SACE coordination measurements. None means no usable sample."""

    ttfc_p50_ms: int | None = None
    clean_rebase_rate: float | None = None
    sibling_reuse_rate: float | None = None
    slice_granularity_p50: int | None = None
    seam_signals_count: int | None = None
    needs_consolidation: bool | None = None
    sgp_auto_rebase_saves: int | None = None
    first_try_valid_call_rate: float | None = None
    mvcc_paths: dict[str, int] = field(default_factory=dict)



@dataclass
class PhaseTimings:
    # Missing phases and runs that never go green are represented by None.
    setup_s: float | None = None
    agents_s: float | None = None
    integration_s: float | None = None
    compile_and_test_s: float | None = None
    total_to_green_s: float | None = None
    time_to_first_edit_s: float | None = None
    agent_p50_ms: float | None = None
    agent_p95_ms: float | None = None


@dataclass
class OracleVerdict:
    f2p_passed: bool
    p2p_passed: bool
    existing_tests_intact: bool
    oracle_sha256: dict[str, str] = field(default_factory=dict)
    layer_results: dict[str, bool] = field(default_factory=dict)
    detail: str = ""

    @property
    def passed(self) -> bool:
        return self.f2p_passed and self.p2p_passed and self.existing_tests_intact


@dataclass
class TrackResult:
    """Everything one track (worktree or sace) produced across all tasks and agents."""

    track: str
    model: str
    fast_mode: bool = False
    agents: list[AgentTelemetry] = field(default_factory=list)
    samples: list[ResourceSample] = field(default_factory=list)
    # task_id -> the integrated result passed the task's check.
    task_results: dict[str, bool] = field(default_factory=dict)
    wall_s: float = 0.0
    cpu_s: float | None = None
    commits: int = 0
    conflicts: int = 0
    retries: int = 0
    error: str | None = None
    notes: list[str] = field(default_factory=list)
    wasted_turns: int = 0
    coordination: dict[str, CoordinationSummary] = field(default_factory=dict)

    phase_timings: dict[str, PhaseTimings] = field(default_factory=dict)
    oracle_verdicts: dict[str, OracleVerdict] = field(default_factory=dict)

    @property
    def tasks_total(self) -> int:
        return len(self.task_results)

    @property
    def tasks_passed(self) -> int:
        return sum(1 for ok in self.task_results.values() if ok)

    @property
    def success_rate(self) -> float | None:
        return round(self.tasks_passed / self.tasks_total, 4) if self.tasks_total else None

    @property
    def total_cost_usd(self) -> float | None:
        costs = [a.cost_usd for a in self.agents if a.cost_usd is not None]
        return round(sum(costs), 6) if costs else None

    def peak(self, key: str) -> float | None:
        values = [getattr(s, key, None) for s in self.samples]
        numbers = [v for v in values if isinstance(v, (int, float))]
        return max(numbers) if numbers else None

    def sum_agents(self, attr: str) -> int:
        return sum(int(getattr(a, attr) or 0) for a in self.agents)

    def summary(self) -> dict[str, float | int | None]:
        """Flat headline metrics (the keys COMPARED_METRICS refers to)."""
        phase_totals: dict[str, float | None] = {}
        for name in ("setup_s", "agents_s", "integration_s", "compile_and_test_s",
                     "total_to_green_s"):
            values = [getattr(timing, name) for timing in self.phase_timings.values()]
            phase_totals[name] = (round(sum(values), 3)
                                  if values and all(value is not None for value in values)
                                  else None)
        return {
            **phase_totals,
            "wall_s": round(self.wall_s, 3),
            "cpu_s": self.cpu_s,
            "cost_usd": self.total_cost_usd,
            "input_tokens": self.sum_agents("input_tokens"),
            "output_tokens": self.sum_agents("output_tokens"),
            "cache_read_input_tokens": self.sum_agents("cache_read_input_tokens"),
            "cache_creation_input_tokens": self.sum_agents("cache_creation_input_tokens"),
            "total_tokens": sum(a.total_tokens for a in self.agents),
            "num_turns": self.sum_agents("num_turns"),
            "tool_calls": sum(a.total_tool_calls for a in self.agents),
            "tool_errors": self.sum_agents("tool_errors"),
            "agent_wall_s_total": round(sum(a.wall_s for a in self.agents), 3),
            "agents_ok": sum(1 for a in self.agents if a.success),
            "agents_total": len(self.agents),
            "tasks_passed": self.tasks_passed,
            "tasks_total": self.tasks_total,
            "success_rate": self.success_rate,
            "commits": self.commits,
            "conflicts": self.conflicts,
            "retries": self.retries,
            "wasted_turns": self.wasted_turns,
            "peak_rss_mb": self.peak("rss_mb"),
            "peak_cpu_pct": self.peak("cpu_pct"),
            "peak_mem_pressure_pct": self.peak("mem_pressure_pct"),
            "peak_disk_mb": self.peak("disk_mb"),
            "peak_procs": self.peak("procs"),
            "server_peak_rss_mb": self.peak("server_rss_mb"),
            "sample_count": len(self.samples),
        }

    def to_dict(self) -> dict[str, Any]:
        out = _fields_dict(self)
        if not self.coordination:
            out.pop("coordination")
        out["summary"] = self.summary()
        return out

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> TrackResult:
        kwargs = _known_fields(cls, data)
        kwargs["agents"] = [AgentTelemetry.from_dict(a) for a in data.get("agents", [])]
        kwargs["samples"] = [ResourceSample.from_dict(s) for s in data.get("samples", [])]
        kwargs["coordination"] = {
            task_id: CoordinationSummary(**_known_fields(CoordinationSummary, summary))
            for task_id, summary in (data.get("coordination") or {}).items()
        }
        for name, kind in (("phase_timings", PhaseTimings), ("oracle_verdicts", OracleVerdict)):
            kwargs[name] = {
                task_id: kind(**_known_fields(kind, entry))
                for task_id, entry in (data.get(name) or {}).items()
            }
        return cls(**kwargs)


@dataclass
class MetricDelta:
    """One metric of baseline vs. candidate."""

    metric: str
    baseline: float | None
    candidate: float | None
    lower_is_better: bool = True

    @property
    def delta(self) -> float | None:
        if self.baseline is None or self.candidate is None:
            return None
        return self.candidate - self.baseline

    @property
    def ratio(self) -> float | None:
        """candidate / baseline (None when either is missing or baseline is 0)."""
        if self.baseline in (None, 0) or self.candidate is None:
            return None
        return self.candidate / self.baseline

    @property
    def improved(self) -> bool | None:
        """True when the candidate is better, False when worse, None on a tie / missing data."""
        d = self.delta
        if d is None or d == 0:
            return None
        return d < 0 if self.lower_is_better else d > 0

    def to_dict(self) -> dict[str, Any]:
        out = _fields_dict(self)
        out.update(delta=self.delta, ratio=self.ratio, improved=self.improved)
        return out

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> MetricDelta:
        return cls(**_known_fields(cls, data))


@dataclass
class EvalComparison:
    """Baseline track vs. candidate track over COMPARED_METRICS."""

    baseline_track: str
    candidate_track: str
    metrics: list[MetricDelta] = field(default_factory=list)

    def metric(self, name: str) -> MetricDelta | None:
        return next((m for m in self.metrics if m.metric == name), None)

    @classmethod
    def from_tracks(cls, baseline: TrackResult, candidate: TrackResult) -> EvalComparison:
        a, b = baseline.summary(), candidate.summary()
        return cls(baseline_track=baseline.track, candidate_track=candidate.track,
                   metrics=[MetricDelta(metric=key, baseline=a.get(key), candidate=b.get(key),
                                        lower_is_better=lower)
                            for key, lower in COMPARED_METRICS])

    def to_dict(self) -> dict[str, Any]:
        return _fields_dict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> EvalComparison:
        kwargs = _known_fields(cls, data)
        kwargs["metrics"] = [MetricDelta.from_dict(m) for m in data.get("metrics", [])]
        return cls(**kwargs)


@dataclass
class RunReport:
    """One full eval run: config, tasks, per-track results and comparisons."""

    run_id: str
    config: EvalConfig
    started_at: str
    finished_at: str = ""
    platform: str = ""
    tasks: list[TaskSpec] = field(default_factory=list)
    tracks: list[TrackResult] = field(default_factory=list)
    comparisons: list[EvalComparison] = field(default_factory=list)
    schema_version: int = SCHEMA_VERSION
    oracle_preflight: dict[str, dict[str, Any]] = field(default_factory=dict)

    def track(self, name: str) -> TrackResult | None:
        return next((t for t in self.tracks if t.track == name), None)

    def to_dict(self) -> dict[str, Any]:
        out = _fields_dict(self)
        for task in out["tasks"]:
            task.pop("oracle_files", None)
            task.pop("reference_files", None)
        return out

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> RunReport:
        kwargs = _known_fields(cls, data)
        kwargs["config"] = EvalConfig.from_dict(data.get("config") or {})
        kwargs["tasks"] = [TaskSpec.from_dict(t) for t in data.get("tasks", [])]
        kwargs["tracks"] = [TrackResult.from_dict(t) for t in data.get("tracks", [])]
        kwargs["comparisons"] = [EvalComparison.from_dict(c)
                                 for c in data.get("comparisons", [])]
        return cls(**kwargs)
