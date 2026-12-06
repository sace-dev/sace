"""Blind A/B review of agent diffs with position-swap debiasing.

Every matched pair is always written to blind_review/<group>/ (diff_a.patch,
diff_b.patch, key.json) so humans can review it for free. An LLM judge runs
only when requested, twice per pair with A and B swapped; a verdict that flips
with position is downgraded to a tie.
"""

from __future__ import annotations

import hashlib
import json
import re
from collections.abc import Callable, Mapping
from pathlib import Path

from .models import ClientKind

CRITERIA = ("spec", "cohesion", "api", "test", "minimalism")

_HEADER_PREFIXES = (
    "From ", "commit ", "Author:", "AuthorDate:", "Commit:", "CommitDate:", "Date:",
    "Subject:", "Merge:", "index ", "similarity index", "dissimilarity index",
    # Mode lines appear in Git diffs but not in exported ones, so they reveal the track.
    "new file mode", "deleted file mode", "old mode", "new mode",
)
_SUBSTITUTIONS = (
    # Temporary directories and benchmark sandboxes.
    (re.compile(r"(?:/private)?/(?:tmp|var/folders|var/tmp)/[^\s:'\"]*"), "<tmp>"),
    (re.compile(r"\b(?:bench|agents|server|onboarding|speculation|policy-trial|build-ramp)-"
                r"[A-Za-z0-9_.-]*[A-Za-z0-9_]{6,}\b"), "<tmp>"),
    # Branch names that reveal the track.
    (re.compile(r"\b(?:agent|candidate|worker)-\d+\b"), "<branch>"),
    (re.compile(r"\bbenchmark/[\w./-]+"), "<branch>"),
    (re.compile(r"\b(?:worktree_shared_target|worktree|sace_sgp)\b", re.IGNORECASE), "<track>"),
    # SACE identifiers, markers, and object IDs.
    (re.compile(r"\bsym_[a-z]{1,5}_\w+"), "<id>"),
    (re.compile(r"\bctr_[0-9a-f]{8,}\b"), "<id>"),
    (re.compile(r"\bsace[\w-]*\b", re.IGNORECASE), "<tool>"),
    (re.compile(r"\b[0-9a-f]{40}(?:[0-9a-f]{24})?\b"), "<sha>"),
)

def sanitize_diff(diff_text: str) -> str:
    """Strip commit headers, branch names, SACE markers, and temp paths from a diff."""
    lines = []
    in_header = False
    for line in diff_text.splitlines():
        if line.startswith("From ") or line.startswith("commit "):
            in_header = True
            continue
        if in_header:
            # A mail or log header runs until the first file diff.
            if not line.startswith("diff --git ") and not line.startswith("--- "):
                continue
            in_header = False
        if line.startswith(_HEADER_PREFIXES):
            continue
        for pattern, replacement in _SUBSTITUTIONS:
            line = pattern.sub(replacement, line)
        lines.append(line)
    return "\n".join(lines).strip("\n") + "\n" if lines else ""

def assign_sides(group: str, tracks: tuple[str, str]) -> dict[str, str]:
    """Deterministically shuffle which track is A, keyed by the group name."""
    first, second = sorted(tracks)
    flip = hashlib.sha256(group.encode()).digest()[0] & 1
    return {"a": second, "b": first} if flip else {"a": first, "b": second}

def write_blind_pair(out_dir: Path, group: str, diffs: Mapping[str, str]) -> tuple[Path, dict[str, str]]:
    """Write sanitized diff_a/diff_b patches and the unblinding key. Costs nothing."""
    if len(diffs) != 2:
        raise ValueError("a blind pair needs exactly two diffs")
    key = assign_sides(group, tuple(diffs))  # type: ignore[arg-type]
    directory = out_dir / "blind_review" / group
    directory.mkdir(parents=True, exist_ok=True)
    for side in ("a", "b"):
        (directory / f"diff_{side}.patch").write_text(sanitize_diff(diffs[key[side]]), encoding="utf-8")
    (directory / "key.json").write_text(json.dumps(key, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return directory, key

def judge_client_for(choice: str, client: ClientKind) -> ClientKind | None:
    """Select the judge. auto judges cross-family: Codex judges Claude, Claude judges Codex."""
    if choice == "none":
        return None
    if choice == "auto":
        return {ClientKind.CLAUDE: ClientKind.CODEX, ClientKind.CODEX: ClientKind.CLAUDE}.get(client)
    return ClientKind(choice)

def judge_prompt(task: str, first: str, second: str) -> str:
    return (
        "You are a blind code reviewer. Two anonymous patches attempt the same task. "
        "Do not run tools; judge only the text below.\n\n"
        f"TASK:\n{task}\n\nPATCH A:\n```diff\n{first}```\n\nPATCH B:\n```diff\n{second}```\n\n"
        "Score each patch from 1 to 10 for: spec (meets the task), cohesion (fits the "
        "codebase's existing structure and style), api (public API quality and docs), "
        "test (quality and coverage of its tests), minimalism (no unnecessary churn). "
        'Reply with only a JSON object: {"verdict": "A" | "B" | "tie", '
        '"scores": {"A": {"spec": n, "cohesion": n, "api": n, "test": n, "minimalism": n}, '
        '"B": {...}}}'
    )

def parse_judgement(text: str) -> dict[str, object] | None:
    """Extract and validate the judge's JSON object, or None if it is unusable."""
    match = re.search(r"\{.*\}", text, re.DOTALL)
    if not match:
        return None
    try:
        data = json.loads(match.group(0))
    except json.JSONDecodeError:
        return None
    if not isinstance(data, dict) or data.get("verdict") not in ("A", "B", "tie"):
        return None
    scores = data.get("scores")
    if not isinstance(scores, dict):
        return None
    for side in ("A", "B"):
        values = scores.get(side)
        if not isinstance(values, dict) or not all(
            type(values.get(name)) in (int, float) and 0 <= values[name] <= 10 for name in CRITERIA
        ):
            return None
    return data

def _winner(verdict: str, shown: Mapping[str, str]) -> str:
    return "tie" if verdict == "tie" else shown[verdict]

def run_blind_judge(judge: Callable[[str], str], task: str, diffs: Mapping[str, str],
                    key: Mapping[str, str]) -> dict[str, dict[str, object]]:
    """Judge a pair twice with A/B swapped and return per-track quality metrics.

    The two runs agree when they pick the same track (or both tie). A verdict
    that follows position instead of content is downgraded to "tie".
    """
    sanitized = {track: sanitize_diff(text) for track, text in diffs.items()}
    orders = ({"A": key["a"], "B": key["b"]}, {"A": key["b"], "B": key["a"]})
    winners: list[str] = []
    scores: dict[str, list[dict[str, float]]] = {track: [] for track in diffs}
    for shown in orders:
        data = parse_judgement(judge(judge_prompt(task, sanitized[shown["A"]], sanitized[shown["B"]])))
        if data is None:
            continue
        winners.append(_winner(data["verdict"], shown))  # type: ignore[arg-type]
        for side, track in shown.items():
            scores[track].append(data["scores"][side])  # type: ignore[index]
    result: dict[str, dict[str, object]] = {}
    if len(winners) == 2:
        agreement = float(winners[0] == winners[1])
        winner = winners[0] if agreement else "tie"
    else:
        agreement, winner = None, None
    for track, runs in scores.items():
        metrics: dict[str, object] = {"judge_swap_agreement": agreement}
        if winner is not None:
            metrics["blind_verdict"] = "tie" if winner == "tie" else ("win" if winner == track else "loss")
        if runs:
            for name in CRITERIA:
                metrics[f"quality_{name}_score"] = sum(run[name] for run in runs) / len(runs)
            metrics["quality_score_avg"] = sum(metrics[f"quality_{name}_score"] for name in CRITERIA) / len(CRITERIA)  # type: ignore[misc]
        result[track] = metrics
    return result

def mock_judge(prompt: str) -> str:
    """Deterministic, position-independent stand-in: the smaller patch wins."""
    parts = re.findall(r"PATCH [AB]:\n```diff\n(.*?)```", prompt, re.DOTALL)
    first, second = (len(part) for part in parts) if len(parts) == 2 else (0, 0)
    verdict = "tie" if first == second else ("A" if first < second else "B")
    score = {name: 7 for name in CRITERIA}
    return json.dumps({"verdict": verdict, "scores": {"A": score, "B": score}})
