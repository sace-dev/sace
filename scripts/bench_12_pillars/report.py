"""Render the same benchmark rows as JSON and side-by-side Markdown."""

from __future__ import annotations

import json
from collections import Counter
from html import escape
from pathlib import Path

from .models import BenchmarkReport, BenchmarkRow, PillarId, PillarMetrics, TrackKind
import statistics
from datetime import datetime, timezone
from typing import Any
from dataclasses import asdict, fields
from .models import failure_summary, trial_failed

COMPARISONS = {
    "pass_rate": True,
    "landed_agents": True,
    "precision": True,
    "recall": True,
    "f1": True,
    "wall_s": False,
    "cpu_s": False,
    "cost_usd": False,
    "effective_cost_per_landed_usd": False,
    "total_tokens": False,
    "tool_search_calls": False,
    "tool_search_wall_s": False,
    "conflicts": False,
    "peak_rss_mb": False,
    "peak_disk_mb": False,
    "policy_violations_escaped": False,
    "spurious_diff_lines": False,
    "p95_rss_mb": False,
    "peak_disk_delta_mb": False,
    "retained_disk_mb": False,
    "holdout_tests_passed": True,
    "lint_warnings": False,
    "duplicate_helpers": False,
    "dead_exports": False,
    "quality_score_avg": True,
}



SECTIONS = {
    "Compute Stress / PSI": {
        "peak_rss_mb": "Peak RSS (MB)", "p95_rss_mb": "p95 RSS (MB)",
        "peak_cpu_pct": "Peak CPU (%)", "p95_cpu_pct": "p95 CPU (%)",
        "peak_processes": "Peak processes", "load_avg_1m_peak": "Peak 1m load average",
        "swap_delta_mb": "Swap delta (MB)", "oom_kills": "OOM kills",
        "psi_cpu_some_ms": "PSI CPU some (ms)", "psi_mem_some_ms": "PSI memory some (ms)",
        "psi_mem_full_ms": "PSI memory full (ms)", "psi_io_some_ms": "PSI IO some (ms)",
        "disk_read_mb": "Disk read (MB)", "disk_write_mb": "Disk write (MB)",
    },
    "Storage Breakdown": {
        "baseline_repo_mb": "Baseline repo (MB)", "peak_disk_mb": "Peak disk (MB)",
        "peak_disk_delta_mb": "Peak disk delta (MB)", "retained_disk_mb": "Retained after teardown (MB)",
    },
    "Phase Timings": {
        "setup_wall_s": "Setup (s)", "agent_wall_s": "Agents (s)",
        "integration_wall_s": "Integration (s)", "verify_wall_s": "Verify (s)",
        "wall_s": "Total wall (s)",
    },
    "Output Quality / Blind Judge": {
        "holdout_passed": "Hidden holdout passed", "holdout_tests_passed": "Holdout tests passed",
        "holdout_tests_total": "Holdout tests total", "lint_warnings": "Strict lint findings",
        "changed_files": "Changed files", "lines_added": "Lines added", "lines_deleted": "Lines deleted",
        "agent_tests_added": "Agent tests added", "duplicate_helpers": "Duplicate helpers (new)", "dead_exports": "Dead exports (new)",
        "quality_score_avg": "Judge score avg",
        "quality_spec_score": "Judge spec", "quality_cohesion_score": "Judge cohesion",
        "quality_api_score": "Judge API", "quality_test_score": "Judge tests",
        "quality_minimalism_score": "Judge minimalism", "blind_verdict": "Blind verdict vs baseline",
        "judge_swap_agreement": "Judge A/B swap agreement",
    },
}



SECTION_FIELDS = {name for section in SECTIONS.values() for name in section} - {"wall_s"}





def excludes_failed(metric: str) -> bool:
    """Latency, wall-time, token, and cost metrics only average trials that passed.

    A run that crashes after 0.6 s would otherwise drag the headline wall time
    down; correctness metrics (pass rate, escapes, landed agents) keep every
    measured trial so failures stay visible there.
    """
    return metric.endswith(("_s", "_ms")) or "cost" in metric or "tokens" in metric





def _usable(row: BenchmarkRow, metric: str) -> bool:
    if row.metrics.error is not None:
        return False
    return not (excludes_failed(metric) and trial_failed(row.metrics))





def pass_counts(rows: list[BenchmarkRow]) -> tuple[int, int]:
    """(passed trials, total trials) for a set of rows."""
    return sum(not trial_failed(row.metrics) for row in rows), len(rows)



METADATA_LABELS = {
    "hardware_profile": "Hardware profile", "instance_type": "EC2 instance type", "hostname": "Host",
    "os": "OS", "kernel": "Kernel", "cpu_model": "CPU", "vcpus": "vCPUs", "ram_gb": "RAM (GB)",
    "sace_sha": "SACE commit", "axum_sha": "axum revision", "hono_sha": "hono revision",
    "rustc_version": "rustc", "node_version": "node", "claude_version": "Claude Code CLI",
    "codex_version": "Codex CLI", "claude_model": "Claude model", "codex_model": "Codex model",
    "preset": "Preset", "repeats": "Repeats",
}



INSTRUCTION_MODES = {"zero_instructions": "zero instructions", "with_preamble": "with preamble"}

def _cell(value: object) -> str:
    if value is None:
        return "—"
    if isinstance(value, bool):
        return "yes" if value else "no"
    if isinstance(value, float):
        return f"{value:.6g}"
    return escape(str(value)).replace("|", "\\|").replace("\n", " ")



def row_mode(report: BenchmarkReport, row: BenchmarkRow) -> str:
    """The row's SACE instruction mode, falling back to the report-wide flag."""
    if row.instruction_mode:
        return row.instruction_mode
    return "zero_instructions" if report.zero_instructions else "with_preamble"

def _groups(report: BenchmarkReport) -> list[list[BenchmarkRow]]:
    groups: dict[tuple[object, ...], list[BenchmarkRow]] = {}
    for row in report.rows:
        key = (row.pillar, row.repo, row.client, row.scope, row.agents, row.repeat, row_mode(report, row))
        groups.setdefault(key, []).append(row)
    return list(groups.values())

def _comparison_summary(groups: list[list[BenchmarkRow]]) -> list[str]:
    wins: Counter[tuple[str, str]] = Counter()
    losses: Counter[tuple[str, str]] = Counter()
    for rows in groups:
        measured = {row.track: row.metrics for row in rows if not row.metrics.error}
        baseline = measured.get(TrackKind.WORKTREE)
        if baseline is None:
            continue
        candidate = measured.get(TrackKind.SACE_SGP)
        if candidate is None:
            continue
        for metric, higher in COMPARISONS.items():
            if excludes_failed(metric) and (trial_failed(baseline) or trial_failed(candidate)):
                continue  # A failed trial's wall time or cost is not a comparable result.
            left, right = getattr(baseline, metric), getattr(candidate, metric)
            if left is None or right is None or left == right:
                continue
            counts = wins if (right > left) == higher else losses
            counts[(TrackKind.SACE_SGP.value, metric)] += 1
    lines: list[str] = []
    for title, counts in (("Where SACE Wins", wins), ("Where SACE Loses", losses)):
        lines += [f"## {title}", ""]
        if not counts:
            lines += ["No matched trials showed a difference in this direction.", ""]
        else:
            lines += [
                f"- `{track}` · `{metric}` in {count} matched trial(s)"
                for (track, metric), count in sorted(counts.items())
            ]
            lines.append("")
    return lines

def render_markdown(report: BenchmarkReport, titles: dict[PillarId, str] | None = None) -> str:
    mixed = len({row_mode(report, row) for row in report.rows}) > 1
    if mixed:
        mode = "mixed (each section names its mode)"
    else:
        mode = "zero instructions" if report.zero_instructions else "with preamble"
        if report.rows:
            mode = INSTRUCTION_MODES.get(row_mode(report, report.rows[0]), mode)
    lines = ["# 12-Pillar Real-Project Benchmark", "", f"**SACE instruction mode** · {mode}", ""]
    if report.synthetic:
        lines += ["Synthetic mock data. These scores do not measure live benchmark performance.", ""]
    lines += [
        "— indicates an unavailable or inapplicable measurement. Comparisons match pillar,",
        "repository, client, scope, and agent count against the isolated worktree baseline.",
        "",
    ]
    lines += _metadata_lines(report)
    groups = _groups(report)
    repeated = any(row.repeat != 1 for row in report.rows)
    lines += _comparison_summary(groups)
    lines += hammer_lines(report)
    lines += aggregate_lines(report, titles)
    for rows in groups:
        first = rows[0]
        title = (titles or {}).get(first.pillar)
        name = f"{first.pillar.value} · {title}" if title else first.pillar.value
        suffix = f" · repeat {first.repeat}" if repeated else ""
        if mixed:
            suffix += f" · {INSTRUCTION_MODES.get(row_mode(report, first), row_mode(report, first))}"
        lines += [f"## {_cell(name)} · {first.repo.value} · {first.client.value} · "
                  f"{first.scope} · {first.agents} agents{suffix}", ""]
        ordered = {row.track: row.metrics for row in rows}
        tracks = [track for track in TrackKind if track in ordered]
        lines.append("| Metric | " + " | ".join(track.value for track in tracks) + " |")
        lines.append("| --- | " + " | ".join("---" for _ in tracks) + " |")
        for item in fields(PillarMetrics):
            if item.name in COORDINATION_FIELDS or item.name in SECTION_FIELDS or item.name in {"notes", "error", "failure_reason"}:
                continue
            values = [getattr(ordered[track], item.name) for track in tracks]
            if all(value is None for value in values) and not item.name.startswith("tool_search_"):
                continue
            name = item.name.replace("tool_search_", "ToolSearch ").replace("_", " ")
            lines.append(f"| {name} | " + " | ".join(_cell(value) for value in values) + " |")
        lines.append("")
        if any(getattr(ordered[track], key) is not None for track in tracks for key in COORDINATION_FIELDS):
            lines += ["### Coordination & SGP Scorecard", "",
                      "| Metric | " + " | ".join(track.value for track in tracks) + " |",
                      "| --- | " + " | ".join("---" for _ in tracks) + " |"]
            for key, label in COORDINATION_FIELDS.items():
                values = (_cell(getattr(ordered[track], key)) for track in tracks)
                lines.append(f"| {label} | " + " | ".join(values) + " |")
            lines.append("")
        for title, labels in SECTIONS.items():
            lines += _section(title, labels, ordered, tracks)
        for track in tracks:
            metrics = ordered[track]
            if metrics.error:
                lines.append(f"- `{track.value}` failed: {_cell(metrics.error)}")
            elif trial_failed(metrics):
                lines.append(f"- `{track.value}` did not pass: {_cell(failure_summary(metrics))}")
            lines += [f"- `{track.value}` · {_cell(note)}" for note in metrics.notes]
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"



def _section(title: str, labels: dict[str, str], ordered: dict[TrackKind, PillarMetrics],
             tracks: list[TrackKind]) -> list[str]:
    """Render one titled metric table, or nothing when every value is unavailable."""
    present = {key: label for key, label in labels.items()
               if any(getattr(ordered[track], key) is not None for track in tracks)}
    if not present or set(present) == {"wall_s"}:
        return []
    lines = [f"### {title}", "", "| Metric | " + " | ".join(track.value for track in tracks) + " |",
             "| --- | " + " | ".join("---" for _ in tracks) + " |"]
    for key, label in present.items():
        lines.append(f"| {label} | " + " | ".join(_cell(getattr(ordered[track], key)) for track in tracks) + " |")
    return [*lines, ""]



def _metadata_lines(report: BenchmarkReport) -> list[str]:
    if report.metadata is None:
        return []
    values = asdict(report.metadata)
    lines = ["## Host & Run Metadata", "", "| Field | Value |", "| --- | --- |"]
    lines += [f"| {label} | {_cell(values[key])} |" for key, label in METADATA_LABELS.items()]
    for index, order in enumerate(report.metadata.track_order, start=1):
        lines.append(f"| Track order, repeat {index} | {_cell(' → '.join(order))} |")
    return [*lines, ""]

def write_report(report: BenchmarkReport, out_dir: Path,
                 titles: dict[PillarId, str] | None = None) -> tuple[Path, ...]:
    """Write results.json and report.md, plus aggregates.json when any trial repeats."""
    json_text = json.dumps(report.to_dict(), indent=2, sort_keys=True, allow_nan=False) + "\n"
    markdown = render_markdown(report, titles)
    out_dir.mkdir(parents=True, exist_ok=True)
    results, scorecard = out_dir / "results.json", out_dir / "report.md"
    results.write_text(json_text, encoding="utf-8")
    scorecard.write_text(markdown, encoding="utf-8")
    if not _repeated(report):
        return results, scorecard
    aggregates = out_dir / "aggregates.json"
    aggregates.write_text(json.dumps(aggregate_repeats(report), indent=2, sort_keys=True,
                                     allow_nan=False) + "\n", encoding="utf-8")
    return results, scorecard, aggregates



COORDINATION_FIELDS = {
    "ttfc_p50_ms": "Time to first commit p50 (ms)",
    "clean_rebase_rate": "Clean rebase rate",
    "sibling_reuse_rate": "Sibling reuse rate",
    "slice_granularity_p50": "Slice granularity p50 (symbols)",
    "sgp_auto_rebase_saves": "SGP auto-rebase saves",
    "first_try_valid_call_rate": "First-try valid call rate",
    "seam_signals_count": "Seam signals",
    "needs_consolidation": "Needs consolidation",
}


# Metrics summarized across repeats: every comparison metric plus hygiene and phases.
AGGREGATE_METRICS = tuple(dict.fromkeys((
    *COMPARISONS, "agent_wall_s", "holdout_tests_total", "changed_files", "lines_added",
    "lines_deleted", "agent_tests_added", "detect_ms", "rebase_s", "speedup", "throughput_per_s",
    "wall_per_landed_s", "duplicate_helpers_after", "dead_exports_after", "provenance_accuracy",
)))





def _repeated(report: BenchmarkReport) -> bool:
    return any(row.repeat > 1 for row in report.rows)





def _spread(values: list[float]) -> dict[str, float | int]:
    """Median, min, max, and inclusive quartiles of one metric across repeats."""
    ordered = sorted(values)
    if len(ordered) > 1:
        q1, _, q3 = statistics.quantiles(ordered, n=4, method="inclusive")
    else:
        q1 = q3 = ordered[0]
    return {"median": statistics.median(ordered), "min": ordered[0], "max": ordered[-1],
            "q1": q1, "q3": q3, "n": len(ordered)}





def blind_record(rows: list[BenchmarkRow]) -> dict[str, Any] | None:
    """Wins, ties, and losses against the worktree baseline across judged blind pairs."""
    verdicts = [row.metrics.blind_verdict for row in rows if row.metrics.blind_verdict in ("win", "tie", "loss")]
    if not verdicts:
        return None
    counts = Counter(verdicts)
    return {"wins": counts["win"], "ties": counts["tie"], "losses": counts["loss"],
            "win_rate": counts["win"] / len(verdicts)}





def aggregate_repeats(report: BenchmarkReport) -> list[dict[str, Any]]:
    """One summary per (pillar, repo, track, client, scope, agents, instruction mode)."""
    buckets: dict[tuple[object, ...], list[BenchmarkRow]] = {}
    for row in report.rows:
        key = (row.pillar, row.repo, row.track, row.client, row.scope, row.agents, row_mode(report, row))
        buckets.setdefault(key, []).append(row)
    summaries = []
    for (pillar, repo, track, client, scope, agents, mode), rows in buckets.items():
        measured = [row for row in rows if row.metrics.error is None]
        passed, total = pass_counts(rows)
        metrics: dict[str, dict[str, float | int]] = {}
        for name in AGGREGATE_METRICS:
            values = [getattr(row.metrics, name) for row in measured if _usable(row, name)]
            numbers = [float(value) for value in values if type(value) in (int, float)]
            if numbers:
                metrics[name] = _spread(numbers)
        holdouts = [row.metrics.holdout_passed for row in measured if row.metrics.holdout_passed is not None]
        summaries.append({
            "pillar": pillar.value, "repo": repo.value, "track": track.value, "client": client.value,
            "scope": scope, "agents": agents, "instruction_mode": mode,
            "repeats": len(rows), "errors": len(rows) - len(measured), "metrics": metrics,
            "passed_count": passed, "total_count": total,
            "failures": [reason for row in rows if (reason := failure_summary(row.metrics))],
            "holdout_pass_rate": sum(holdouts) / len(holdouts) if holdouts else None,
            "blind": blind_record(measured) if track not in (TrackKind.WORKTREE,
                                                             TrackKind.WORKTREE_SHARED_TARGET) else None,
        })
    return summaries





def _spread_cell(spread: dict[str, float | int] | None) -> str:
    if spread is None:
        return "—"
    return (f"{_cell(float(spread['median']))} ({_cell(float(spread['min']))}–{_cell(float(spread['max']))}; "
            f"IQR {_cell(float(spread['q1']))}–{_cell(float(spread['q3']))})")





def _blind_cell(record: dict[str, Any] | None) -> str:
    if record is None:
        return "—"
    return f"{record['wins']}/{record['ties']}/{record['losses']} ({record['win_rate']:.0%})"





def aggregate_lines(report: BenchmarkReport, titles: dict[PillarId, str] | None = None,
                    heading: str = "##") -> list[str]:
    """The Aggregated Summary Table across repeats, or nothing for single-repeat runs."""
    if not _repeated(report):
        return []
    summaries = aggregate_repeats(report)
    groups: dict[tuple[object, ...], dict[str, dict[str, Any]]] = {}
    for summary in summaries:
        key = (summary["pillar"], summary["repo"], summary["client"], summary["scope"],
               summary["agents"], summary["instruction_mode"])
        groups.setdefault(key, {})[summary["track"]] = summary
    lines = [f"{heading} Aggregated Summary Across Repeats", "",
             "Each cell is the median (min–max; IQR q1–q3) across repeats. Blind W/T/L counts "
             "SACE wins, ties, and losses against the worktree baseline across judged pairs. "
             "Configurations that ran once are omitted here.", ""]
    for (pillar, repo, client, scope, agents, mode), by_track in groups.items():
        count = max(summary["repeats"] for summary in by_track.values())
        if count < 2:
            continue  # Single-repeat configurations have no spread; their rows appear below.
        tracks = [track.value for track in TrackKind if track.value in by_track]
        title = (titles or {}).get(PillarId(pillar))
        name = f"{pillar} · {title}" if title else pillar
        lines += [f"{heading}# {_cell(name)} · {repo} · {client} · {scope} · {agents} agents · "
                  f"{INSTRUCTION_MODES.get(str(mode), mode)} (n={count})", "",
                  "| Metric | " + " | ".join(tracks) + " |", "| --- | " + " | ".join("---" for _ in tracks) + " |"]
        for metric in AGGREGATE_METRICS:
            spreads = [by_track[track]["metrics"].get(metric) for track in tracks]
            if all(spread is None for spread in spreads):
                continue
            lines.append(f"| {metric.replace('_', ' ')} | " + " | ".join(_spread_cell(spread) for spread in spreads) + " |")
        lines.append("| Passed trials | " + " | ".join(
            f"{by_track[track]['passed_count']}/{by_track[track]['total_count']}" for track in tracks) + " |")
        rates = [by_track[track]["holdout_pass_rate"] for track in tracks]
        if any(rate is not None for rate in rates):
            lines.append("| Holdout pass rate | " + " | ".join(
                "—" if rate is None else f"{rate:.0%}" for rate in rates) + " |")
        blind = [by_track[track]["blind"] for track in tracks]
        if any(record is not None for record in blind):
            lines.append("| Blind W/T/L (win rate) | " + " | ".join(_blind_cell(record) for record in blind) + " |")
        lines.append("")
    return lines





def hammer_lines(report: BenchmarkReport, heading: str = "##") -> list[str]:
    """The sace-hammer load and chaos table, or nothing when no hammer ran."""
    if not report.hammer_results:
        return []
    from .hammer import HAMMER_COLUMNS

    lines = [f"{heading} sace-hammer Load & Chaos", "",
             "Zero-LLM virtual agents against a fresh SGP server. Commit latency is the "
             "hammer's compile lane; lost writes are landed commits missing from the branch log.", "",
             "| " + " | ".join(HAMMER_COLUMNS.values()) + " |",
             "| " + " | ".join("---" for _ in HAMMER_COLUMNS) + " |"]
    for result in report.hammer_results:
        lines.append("| " + " | ".join(_cell(result.get(key)) for key in HAMMER_COLUMNS) + " |")
    lines.append("")
    lines += [f"- {result.get('agents')} agents failed: {_cell(result['error'])}"
              for result in report.hammer_results if result.get("error")]
    return [*lines, ""] if lines[-1] else lines





# One headline metric per pillar and whether higher is better.
HEADLINE = {
    PillarId.P1: ("wall_s", False), PillarId.P2: ("f1", True), PillarId.P3: ("pass_rate", True),
    PillarId.P4: ("detect_ms", False), PillarId.P5: ("speedup", True), PillarId.P6: ("rebase_s", False),
    PillarId.P7: ("pass_rate", True), PillarId.P8: ("spurious_diff_lines", False),
    PillarId.P9: ("duplicate_helpers_after", False), PillarId.P10: ("policy_violations_escaped", False),
    PillarId.P11: ("provenance_accuracy", True), PillarId.P12: ("wall_s", False),
}



DIMENSIONS = {
    "1. Correctness & Landing": ("pass_rate", "landed_agents", "holdout_tests_passed", "f1",
                                 "regression_recall", "provenance_accuracy"),
    "2. Speed & Throughput": ("wall_s", "agent_wall_s", "wall_per_landed_s", "ttfc_p50_ms",
                              "throughput_per_s", "detect_ms", "rebase_s", "speedup"),
    "3. Cost & Tokens": ("cost_usd", "effective_cost_per_landed_usd", "total_tokens",
                         "tool_search_calls", "wasted_agent_tokens"),
    "4. Compute & Storage": ("peak_rss_mb", "p95_rss_mb", "peak_cpu_pct", "peak_disk_mb",
                             "peak_disk_delta_mb", "retained_disk_mb", "psi_mem_some_ms", "lock_wait_s"),
    "5. Output Quality & Hygiene": ("lint_warnings", "spurious_diff_lines", "duplicate_helpers",
                                    "dead_exports", "quality_score_avg", "judge_swap_agreement"),
}





def _track_medians(rows: list[BenchmarkRow], metric: str) -> dict[TrackKind, float]:
    values: dict[TrackKind, list[float]] = {}
    for row in rows:
        value = getattr(row.metrics, metric)
        if _usable(row, metric) and type(value) in (int, float):
            values.setdefault(row.track, []).append(float(value))
    return {track: statistics.median(found) for track, found in values.items()}





def _delta(baseline: float | None, candidate: float | None, higher: bool) -> str:
    if baseline is None or candidate is None:
        return "—"
    if baseline == candidate:
        return "even"
    better = (candidate > baseline) == higher
    if baseline > 0 and candidate > 0:
        ratio = max(baseline, candidate) / min(baseline, candidate)
        return f"{ratio:.2f}× {'better' if better else 'worse'}"
    return f"{candidate - baseline:+.6g} ({'better' if better else 'worse'})"





def _headline_lines(report: BenchmarkReport, titles: dict[PillarId, str] | None) -> list[str]:
    tracks = (TrackKind.WORKTREE, TrackKind.SACE_SGP)
    lines = ["| Pillar | Headline metric | worktree | sace_sgp | SACE vs worktree | "
             "Passed (worktree / sace_sgp) | Blind W/T/L |",
             "| --- | --- | --- | --- | --- | --- | --- |"]
    for pillar in PillarId:
        rows = [row for row in report.rows if row.pillar is pillar]
        if not rows:
            continue
        metric, higher = HEADLINE[pillar]
        medians = _track_medians(rows, metric)
        sgp = medians.get(TrackKind.SACE_SGP)
        record = blind_record([row for row in rows if row.track is TrackKind.SACE_SGP])
        title = (titles or {}).get(pillar)
        name = f"{pillar.value} · {title}" if title else pillar.value
        arrow = "↑" if higher else "↓"
        passed = " / ".join(_pass_cell([row for row in rows if row.track is track])
                            for track in tracks)
        lines.append(
            f"| {_cell(name)} | {metric.replace('_', ' ')} {arrow} | "
            + " | ".join(_cell(medians.get(track)) for track in tracks)
            + f" | {_delta(medians.get(TrackKind.WORKTREE), sgp, higher)} | {passed} | {_blind_cell(record)} |"
        )
    lines += ["", "Latency, wall-time, token, and cost medians include only trials that passed; "
              "the Passed column counts passed/total trials per track."]
    return [*lines, ""]





def _pass_cell(rows: list[BenchmarkRow]) -> str:
    if not rows:
        return "—"
    passed, total = pass_counts(rows)
    return f"{passed}/{total}"







def failure_lines(report: BenchmarkReport) -> list[str]:
    """Every failed or errored trial with its reason; such rows never feed timing or cost medians."""
    failed = [(row, reason) for row in report.rows if (reason := failure_summary(row.metrics))]
    lines = ["## Failed Trials", ""]
    if not failed:
        return [*lines, "Every trial passed.", ""]
    lines += ["| Pillar | Repo | Track | Client | Scope | Agents | Repeat | Reason |",
              "| --- | --- | --- | --- | --- | --- | --- | --- |"]
    lines += [f"| {row.pillar.value} | {row.repo.value} | {row.track.value} | {row.client.value} | "
              f"{row.scope} | {row.agents} | {row.repeat} | {_cell(reason[:400])} |" for row, reason in failed]
    return [*lines, ""]





def _holdout_rates(rows: list[BenchmarkRow], tracks: list[TrackKind]) -> list[str] | None:
    """Per-track hidden holdout pass rates, or None when no row ran a holdout."""
    rates = []
    for track in tracks:
        passed = [row.metrics.holdout_passed for row in rows
                  if row.track is track and row.metrics.holdout_passed is not None]
        rates.append(f"{sum(passed) / len(passed):.0%}" if passed else "—")
    return None if all(rate == "—" for rate in rates) else rates





def _dimension_lines(report: BenchmarkReport) -> list[str]:
    tracks = [track for track in TrackKind if any(row.track is track for row in report.rows)]
    lines: list[str] = []
    for title, metrics in DIMENSIONS.items():
        table = []
        for pillar in PillarId:
            rows = [row for row in report.rows if row.pillar is pillar]
            for metric in metrics:
                medians = _track_medians(rows, metric)
                if medians:
                    table.append(f"| {pillar.value} | {metric.replace('_', ' ')} | "
                                 + " | ".join(_cell(medians.get(track)) for track in tracks) + " |")
            if title.startswith("5.") and (rates := _holdout_rates(rows, tracks)):
                table.append(f"| {pillar.value} | hidden holdout pass rate | " + " | ".join(rates) + " |")
        lines += [f"### {title}", ""]
        if not table:
            lines += ["No trial measured this dimension.", ""]
            continue
        lines += ["| Pillar | Metric (median) | " + " | ".join(track.value for track in tracks) + " |",
                  "| --- | --- | " + " | ".join("---" for _ in tracks) + " |", *table, ""]
    return lines





def render_eval_doc(report: BenchmarkReport, titles: dict[PillarId, str] | None = None,
                    results_path: str | None = None, generated: datetime | None = None) -> str:
    """A publishable Markdown evaluation for docs/evals/: hardware, headline, the five
    dimensions, sace-hammer, and repeat statistics."""
    metadata = report.metadata
    when = (generated or datetime.now(timezone.utc)).strftime("%Y-%m-%d")
    modes = sorted({INSTRUCTION_MODES.get(row_mode(report, row), row_mode(report, row)) for row in report.rows})
    clients = sorted({row.client.value for row in report.rows})
    repeats = metadata.repeats if metadata else max((row.repeat for row in report.rows), default=1)
    profile = (metadata.hardware_profile or metadata.instance_type) if metadata else None
    lines = [f"# SACE vs. Git Worktrees: 12-Pillar Benchmark Evaluation ({profile or 'unlabeled host'})", ""]
    if report.synthetic:
        lines += ["> **Synthetic mock data.** This document exercises the report pipeline only; "
                  "its numbers do not measure SACE or Git worktree performance.", ""]
    lines += [f"- **Generated:** {when}", f"- **Preset:** {_cell(metadata.preset if metadata else None)}",
              f"- **Instruction modes:** {', '.join(modes) or '—'}", f"- **Clients:** {', '.join(clients) or '—'}",
              f"- **Repeats:** {repeats} (track order alternates by repeat)",
              f"- **Trials:** {len(report.rows)} ({sum(row.metrics.error is not None for row in report.rows)} errored, "
              f"{sum(trial_failed(row.metrics) for row in report.rows)} failed or errored)",
              f"- **Raw data:** `{results_path or 'results.json'}`", ""]
    lines += ["## Hardware & Toolchain", ""]
    lines += _metadata_lines(report)[2:] if metadata else ["No host metadata was recorded.", ""]
    lines += ["## Executive Headline", "",
              "Medians across every repository, client, agent count, instruction mode, and repeat. "
              "This table is formatted for `docs/GOALS_AND_ROADMAP.md`.", ""]
    lines += _headline_lines(report, titles)
    lines += failure_lines(report)
    lines += ["## Five Dimensions", ""]
    lines += _dimension_lines(report)
    hammer = hammer_lines(report)
    lines += hammer if hammer else ["## sace-hammer Load & Chaos", "", "sace-hammer did not run in this evaluation.", ""]
    aggregates = aggregate_lines(report, titles, heading="##")
    lines += aggregates if aggregates else ["## Aggregated Summary Across Repeats", "",
                                            "Each configuration ran once; there is no spread to report.", ""]
    lines += _comparison_summary(_groups(report))
    lines += ["## Methodology", "",
              "- Every track starts from the same pinned upstream checkout (axum and hono revisions above) "
              "and verifies the landed result with identical checks.",
              "- Track order alternates by repeat (odd: worktree first, even: SACE first) to cancel warm-cache bias.",
              "- Hidden holdout tests are injected only after the agents finish and are removed afterwards.",
              "- Tier 2 hygiene counts duplicate helpers, dead exports, and spurious lines from the landed diff "
              "with the same static heuristics for every track.",
              "- Blind review pairs are sanitized and A/B-shuffled; `auto` judging is cross-family "
              "(Codex judges Claude runs and vice versa) and swap-debiased.", ""]
    return "\n".join(lines).rstrip() + "\n"





def write_eval_doc(report: BenchmarkReport, path: Path, titles: dict[PillarId, str] | None = None,
                   results_path: Path | None = None) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(render_eval_doc(report, titles, str(results_path) if results_path else None),
                    encoding="utf-8")
    return path
