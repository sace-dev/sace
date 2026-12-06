"""Data shared by the benchmark scenarios, runners, and reports."""

from __future__ import annotations

from dataclasses import asdict, dataclass, field, fields
from enum import Enum
from typing import Any

class PillarId(str, Enum):
    P1 = "P1"
    P2 = "P2"
    P3 = "P3"
    P4 = "P4"
    P5 = "P5"
    P6 = "P6"
    P7 = "P7"
    P8 = "P8"
    P9 = "P9"
    P10 = "P10"
    P11 = "P11"
    P12 = "P12"

class TrackKind(str, Enum):
    WORKTREE = "worktree"
    WORKTREE_SHARED_TARGET = "worktree_shared_target"
    SACE_SGP = "sace_sgp"

class ClientKind(str, Enum):
    CLAUDE = "claude"
    CODEX = "codex"
    SCRIPTED = "scripted"
    MOCK = "mock"

class RepoKind(str, Enum):
    AXUM = "axum"
    HONO = "hono"

@dataclass
class PillarMetrics:
    """None means a metric was unavailable or inapplicable."""

    pass_rate: float | None = None
    landed_agents: int | None = None
    total_agents: int | None = None
    wall_s: float | None = None
    cpu_s: float | None = None
    cost_usd: float | None = None
    effective_cost_per_landed_usd: float | None = None
    total_tokens: int | None = None
    cache_read_tokens: int | None = None
    cache_write_tokens: int | None = None
    tool_search_calls: int | None = None
    turns: int | None = None
    tool_calls: int | None = None
    tool_errors: int | None = None
    first_try_valid_call_rate: float | None = None
    ttfc_p50_ms: float | None = None
    clean_rebase_rate: float | None = None
    sibling_reuse_rate: float | None = None
    slice_granularity_p50: float | None = None
    sgp_auto_rebase_saves: int | None = None
    seam_signals_count: int | None = None
    needs_consolidation: bool | None = None
    conflicts: int | None = None
    resolver_turns: int | None = None
    resolver_cost_usd: float | None = None
    precision: float | None = None
    recall: float | None = None
    f1: float | None = None
    peak_rss_mb: float | None = None
    peak_disk_mb: float | None = None
    peak_cpu_pct: float | None = None
    policy_violations_escaped: int | None = None
    policy_block_latency_ms: float | None = None
    spurious_diff_lines: int | None = None
    tool_search_wall_s: float | None = None
    wall_per_landed_s: float | None = None
    coordinator_cost_usd: float | None = None
    throughput_per_s: float | None = None
    lock_wait_s: float | None = None
    detect_ms: float | None = None
    green_fix_s: float | None = None
    wasted_ci_build_s: float | None = None
    wasted_agent_tokens: int | None = None
    scoped_s: float | None = None
    full_suite_s: float | None = None
    speedup: float | None = None
    regression_recall: float | None = None
    rebase_s: float | None = None
    rebuild_s: float | None = None
    healthy_degradation: bool | None = None
    remaining_locks: int | None = None
    reclaimed_mb: float | None = None
    remaining_temp_paths: int | None = None
    import_s: float | None = None
    export_s: float | None = None
    idle_sidecar_pids: int | None = None
    duplicate_helpers_before: int | None = None
    duplicate_helpers_after: int | None = None
    dead_exports_before: int | None = None
    dead_exports_after: int | None = None
    changed_lines_before: int | None = None
    changed_lines_after: int | None = None
    policy_escape_rate: float | None = None
    policy_bypass_block_rate: float | None = None
    provenance_accuracy: float | None = None
    aborted_agents: int | None = None
    # Compute stress: trial process tree percentiles and host-wide pressure deltas.
    p95_cpu_pct: float | None = None
    p95_rss_mb: float | None = None
    load_avg_1m_peak: float | None = None
    swap_delta_mb: float | None = None
    oom_kills: int | None = None
    peak_processes: int | None = None
    psi_cpu_some_ms: float | None = None
    psi_mem_some_ms: float | None = None
    psi_mem_full_ms: float | None = None
    psi_io_some_ms: float | None = None
    disk_read_mb: float | None = None
    disk_write_mb: float | None = None
    # Storage breakdown relative to the starting checkout.
    baseline_repo_mb: float | None = None
    peak_disk_delta_mb: float | None = None
    retained_disk_mb: float | None = None
    # Phase wall times. wall_s stays the total start-to-finish time.
    setup_wall_s: float | None = None
    agent_wall_s: float | None = None
    integration_wall_s: float | None = None
    verify_wall_s: float | None = None
    # Output quality: hidden holdouts, lint, diff shape, and blind A/B judging.
    holdout_passed: bool | None = None
    holdout_tests_passed: int | None = None
    holdout_tests_total: int | None = None
    lint_warnings: int | None = None
    changed_files: int | None = None
    lines_added: int | None = None
    lines_deleted: int | None = None
    agent_tests_added: int | None = None
    # Tier 2 static diff hygiene: newly added helpers duplicated by name or normalized
    # body, and new public functions or exports never referenced elsewhere in the diff.
    duplicate_helpers: int | None = None
    dead_exports: int | None = None
    quality_score_avg: float | None = None
    quality_spec_score: float | None = None
    quality_cohesion_score: float | None = None
    quality_api_score: float | None = None
    quality_test_score: float | None = None
    quality_minimalism_score: float | None = None
    blind_verdict: str | None = None
    judge_swap_agreement: float | None = None
    notes: list[str] = field(default_factory=list)
    error: str | None = None
    # Why a trial that ran to completion did not pass (pass_rate 0 or nothing landed).
    failure_reason: str | None = None

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> PillarMetrics:
        return cls(**{item.name: data[item.name] for item in fields(cls) if item.name in data})

def trial_failed(metrics: PillarMetrics) -> bool:
    """True for a crashed trial, a 0 pass rate, or agents that landed nothing."""
    if metrics.error is not None or metrics.pass_rate == 0:
        return True
    return bool(metrics.total_agents) and metrics.landed_agents == 0



def failure_summary(metrics: PillarMetrics) -> str | None:
    """A non-empty reason for a failed trial, or None when it passed."""
    if not trial_failed(metrics):
        return None
    if metrics.error:
        return metrics.error
    if metrics.failure_reason:
        return metrics.failure_reason
    parts = []
    if metrics.pass_rate is not None:
        parts.append(f"pass rate {metrics.pass_rate:g}")
    if metrics.total_agents:
        parts.append(f"{metrics.landed_agents or 0}/{metrics.total_agents} agents landed")
    detail = "; ".join(note for note in metrics.notes if note)
    return ("did not pass: " + ", ".join(parts or ["no passing result"])
            + (f" ({detail})" if detail else " (the scenario recorded no further detail)"))



@dataclass
class BenchmarkRow:
    pillar: PillarId
    repo: RepoKind
    track: TrackKind
    client: ClientKind
    agents: int
    metrics: PillarMetrics
    scope: str = "standard"
    repeat: int = 1
    # "zero_instructions" or "with_preamble"; None in reports that predate the field.
    instruction_mode: str | None = None

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> BenchmarkRow:
        return cls(
            pillar=PillarId(data["pillar"]),
            repo=RepoKind(data["repo"]),
            track=TrackKind(data["track"]),
            client=ClientKind(data["client"]),
            agents=data["agents"],
            metrics=PillarMetrics.from_dict(data["metrics"]),
            scope=data.get("scope", "standard"),
            repeat=data.get("repeat", 1),
            instruction_mode=data.get("instruction_mode"),
        )

@dataclass
class RunMetadata:
    """Host, toolchain, and pinned-revision facts needed to reproduce a run."""

    hostname: str | None = None
    os: str | None = None
    kernel: str | None = None
    cpu_model: str | None = None
    vcpus: int | None = None
    ram_gb: float | None = None
    hardware_profile: str | None = None
    instance_type: str | None = None
    sace_sha: str | None = None
    axum_sha: str | None = None
    hono_sha: str | None = None
    rustc_version: str | None = None
    node_version: str | None = None
    claude_version: str | None = None
    codex_version: str | None = None
    claude_model: str | None = None
    codex_model: str | None = None
    preset: str | None = None
    repeats: int = 1
    track_order: list[list[str]] = field(default_factory=list)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> RunMetadata:
        return cls(**{item.name: data[item.name] for item in fields(cls) if item.name in data})



@dataclass
class BenchmarkReport:
    rows: list[BenchmarkRow] = field(default_factory=list)
    synthetic: bool = False
    schema_version: int = 1
    zero_instructions: bool = False
    metadata: RunMetadata | None = None
    # One structured sace-hammer scorecard per configured agent count.
    hammer_results: list[dict[str, Any]] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "synthetic": self.synthetic,
            "zero_instructions": self.zero_instructions,
            "metadata": asdict(self.metadata) if self.metadata is not None else None,
            "hammer_results": [dict(result) for result in self.hammer_results],
            "rows": [
                {
                    **asdict(row),
                    "pillar": row.pillar.value,
                    "repo": row.repo.value,
                    "track": row.track.value,
                    "client": row.client.value,
                }
                for row in self.rows
            ],
        }

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> BenchmarkReport:
        if data.get("schema_version", 1) != 1:
            raise ValueError("unsupported benchmark report schema")
        # Older v1 files predate metadata, repeats, and the extended metrics.
        metadata = data.get("metadata")
        return cls(
            metadata=RunMetadata.from_dict(metadata) if isinstance(metadata, dict) else None,
            rows=[BenchmarkRow.from_dict(row) for row in data["rows"]],
            synthetic=data.get("synthetic", False),
            zero_instructions=data.get("zero_instructions", False),
            hammer_results=[dict(result) for result in data.get("hammer_results", [])
                            if isinstance(result, dict)],
        )
