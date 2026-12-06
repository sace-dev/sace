"""Track runners of the A/B LLM-agent eval (issue #37): the same model, the same per-agent task
prompts, N concurrent headless `claude -p` agents, two ways to reach the code.

  Track A (`worktree`, baseline): one `git worktree` + branch per agent; agents get only the
      built-in file and shell tools. An integrator then
      merges the branches into `main` in agent order; every conflicting merge is handed to a
      resolver `claude -p` session in the main checkout (all of its turns are wasted work). The
      task's `check_command` decides pass/fail on the integrated tree.
  Track B (`sace`, candidate): every agent reaches the code ONLY through one shared `sace-server`
      through the direct SGP CLI. Each agent has its own session and scratch cwd.
      Ephemeral mode boots one server per task (own data dir, one bearer token per agent, the
      fixture imported once) and samples it; live mode (`EvalConfig.sace_url` is the server
      origin or repository SGP URL) runs each task on a fresh branch of
      the server's existing repo. The verdict comes from the server's `run_tests` on the final ref.
  `mock`: offline and deterministic. Synthesises stream-json transcripts that go through the
      same parser, plus resource samples, so the CLI -> results.json -> report.md pipeline is
      testable without `claude`, a network or a server.

Every runner returns one `models.TrackResult` per track (agents, 1 s samples, per-task verdicts,
commits, conflicts, retries, notes). Resource sampling and server discovery reuse
`scripts/worktree_vs_sace_bench.py` (process-tree RSS / CPU, memory pressure, disk, `/metrics`).
Stdlib only.
"""
from __future__ import annotations
import hashlib
import json
import os
import random
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import zlib
from pathlib import Path
from . import models
from . import pricing
from . import stream_parser


SCRIPTS_DIR = Path(__file__).resolve().parent.parent


PY_ADAPTER = SCRIPTS_DIR.parent / "adapters" / "py" / "sace_adapter_py.py"


REPO_ID = "abeval"


# Built-in Claude Code tools of the baseline track (file reads / edits / search / shell).
WORKTREE_TOOLS = ("Bash", "Read", "Edit", "MultiEdit", "Write", "Grep", "Glob", "LS")


# Safe mode keeps personal integrations out of both tracks while preserving authentication.
WORKTREE_AGENT_ARGS = ("--safe-mode", "--tools", ",".join(WORKTREE_TOOLS),
                       "--allowedTools", ",".join(WORKTREE_TOOLS))
SACE_AGENT_ARGS = ("--safe-mode", "--tools", "Bash", "--allowedTools", "Bash(sgp *)")


# Tool-result text that means the agent hit a merge / commit conflict (git or SACE).
CONFLICT_SIGNALS = re.compile(
    r"CONFLICT \(|^<<<<<<< |Automatic merge failed|needs_rebase\W+true|WriteConflict|"
    r"ContainerConflict|ScopeCollision", re.MULTILINE)


GIT = ["git", "-c", "user.name=ab-eval", "-c", "user.email=ab-eval@example.invalid",
       "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]


class EvalError(RuntimeError):
    """The harness itself failed (not an agent): the run is not a valid data point."""


def _bench():
    """`scripts/worktree_vs_sace_bench.py` (Sampler, rusage_cpu_s, free_port, find_server_bin)."""
    if str(SCRIPTS_DIR) not in sys.path:
        sys.path.insert(0, str(SCRIPTS_DIR))
    import worktree_vs_sace_bench
    return worktree_vs_sace_bench


def _sh(cmd: list[str], cwd: Path, check: bool = True) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    if check and proc.returncode != 0:
        raise EvalError(f"{' '.join(cmd[:6])} (cwd={cwd}) exited {proc.returncode}: "
                        f"{proc.stdout[-800:]}{proc.stderr[-1200:]}")
    return proc


def shortstat(text: str) -> dict[str, int]:
    """Parse `git diff --shortstat` (diff minimality: files changed, insertions, deletions)."""

    def grab(pattern: str) -> int:
        match = re.search(pattern, text)
        return int(match.group(1)) if match else 0

    return {"files_changed": grab(r"(\d+) files? changed"),
            "insertions": grab(r"(\d+) insertions?\(\+\)"),
            "deletions": grab(r"(\d+) deletions?\(-\)")}




def fixture_task(task: models.TaskSpec, config: models.EvalConfig) -> models.TaskSpec:
    """Strip instruction files from every directory before creating the fixture."""
    if not config.zero_instructions:
        return task
    files = {path: body for path, body in task.files.items()
             if Path(path).name.casefold() not in {"agents.md", "claude.md", "claude.local.md"}
             and ".claude" not in Path(path).parts}
    return models.TaskSpec.from_dict(dict(task.to_dict(), files=files))
def write_fixture(task: models.TaskSpec, dest: Path, git: bool = True) -> str | None:
    """Materialise `task.files` under a fresh `dest`; with `git`, commit it on `main` and return
    the fixture commit SHA (the diff-minimality base)."""
    if dest.exists():
        raise EvalError(f"{dest} already exists")
    dest.mkdir(parents=True)
    root = dest.resolve()
    for rel, content in sorted(task.files.items()):
        path = (root / rel).resolve()
        if root not in path.parents:
            raise EvalError(f"task {task.task_id}: fixture path escapes the repo: {rel!r}")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    if not git:
        return None
    _sh(GIT + ["init", "-q", "-b", "main"], cwd=dest)
    _sh(GIT + ["add", "-A"], cwd=dest)
    _sh(GIT + ["commit", "-q", "--allow-empty", "-m", f"ab-eval fixture: {task.task_id}"], cwd=dest)
    return _sh(GIT + ["rev-parse", "HEAD"], cwd=dest).stdout.strip()


def run_process(cmd: list[str], cwd: Path, timeout_s: float, env: dict[str, str] | None = None,
                log_path: Path | None = None) -> models.RunnerOutput:
    """Run one agent process to completion. A timeout kills its whole process group (the run
    still counts, with `timed_out`). The raw stream-json transcript is kept at `log_path`."""
    t0 = time.monotonic()
    try:
        proc = subprocess.Popen(cmd, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True, env=env,
                                start_new_session=True)
    except OSError as e:
        raise EvalError(f"cannot start {cmd[0]!r}: {e}") from e
    timed_out = False
    try:
        out, err = proc.communicate(timeout=timeout_s)
    except subprocess.TimeoutExpired:
        timed_out = True
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        out, err = proc.communicate()
    if log_path is not None:
        log_path.parent.mkdir(parents=True, exist_ok=True)
        log_path.write_text(out or "", encoding="utf-8")
    return models.RunnerOutput(exit_code=proc.returncode, stdout_lines=(out or "").splitlines(),
                               stderr=(err or "")[-20000:], wall_s=round(time.monotonic() - t0, 3),
                               timed_out=timed_out)


def _tool_result_text(block: dict[str, object]) -> str:
    content = block.get("content")
    if isinstance(content, list):
        return "\n".join(str(c.get("text", "")) for c in content if isinstance(c, dict))
    return str(content or "")


def parse_stream_json(lines: list[str], *, agent_id: str, track: str, task_id: str, model: str,
                      fast_mode: bool = False) -> tuple[models.AgentTelemetry, dict[str, int]]:
    """Fold a `claude -p --output-format stream-json --verbose` transcript into telemetry.

    Tokens, turns and cost come from the final `result` event (cumulative, authoritative);
    per-message usage is summed only when the session died before `result`. Also returns
    `wasted_turns` (assistant turns that directly follow a failed tool result or a merge /
    commit conflict, i.e. repair work) and `conflict_signals` (tool results reporting one).
    """
    keys = ("input_tokens", "output_tokens", "cache_read_input_tokens",
            "cache_creation_input_tokens")
    tel = models.AgentTelemetry(agent_id=agent_id, track=track, task_id=task_id, model=model,
                                fast_mode=fast_mode)
    summed = dict.fromkeys(keys, 0)
    summed_1h = 0
    seen: set[str] = set()
    wasted = conflicts = 0
    pending_waste = False
    final: dict[str, object] | None = None
    for raw in lines:
        raw = raw.strip()
        if not raw.startswith("{"):
            continue
        try:
            event = json.loads(raw)
        except json.JSONDecodeError:
            continue
        if not isinstance(event, dict):
            continue
        kind = event.get("type")
        if kind == "system" and event.get("subtype") == "init":
            tel.session_id = event.get("session_id") or tel.session_id
            tel.model = str(event.get("model") or tel.model)
        elif kind == "assistant":
            msg = event.get("message") or {}
            msg_id = str(msg.get("id") or f"anon-{len(seen)}")
            if msg_id not in seen:
                seen.add(msg_id)
                if pending_waste:
                    wasted += 1
                    pending_waste = False
                usage = msg.get("usage") or {}
                for key in keys:
                    summed[key] += int(usage.get(key) or 0)
                summed_1h += int((usage.get("cache_creation") or {}).get("ephemeral_1h_input_tokens") or 0)
            for block in msg.get("content") or []:
                if isinstance(block, dict) and block.get("type") == "tool_use":
                    name = str(block.get("name") or "?")
                    tel.tool_calls[name] = tel.tool_calls.get(name, 0) + 1
        elif kind == "user":
            content = (event.get("message") or {}).get("content")
            for block in content if isinstance(content, list) else []:
                if not isinstance(block, dict) or block.get("type") != "tool_result":
                    continue
                hit = bool(CONFLICT_SIGNALS.search(_tool_result_text(block)))
                conflicts += int(hit)
                if block.get("is_error"):
                    tel.tool_errors += 1
                if hit or block.get("is_error"):
                    pending_waste = True
        elif kind == "result":
            final = event
    usage, one_hour = summed, summed_1h
    if final is not None:
        final_usage = final.get("usage")
        if isinstance(final_usage, dict):
            usage = {key: int(final_usage.get(key) or 0) for key in keys}
            one_hour = int((final_usage.get("cache_creation") or {}).get("ephemeral_1h_input_tokens")
                           or 0) or summed_1h
        tel.num_turns = int(final.get("num_turns") or len(seen))
        tel.is_error = bool(final.get("is_error"))
        tel.success = final.get("subtype") == "success" and not tel.is_error
        cost = final.get("total_cost_usd")
        tel.reported_cost_usd = float(cost) if isinstance(cost, (int, float)) else None
        api_ms = final.get("duration_api_ms")
        tel.duration_api_ms = float(api_ms) if isinstance(api_ms, (int, float)) else None
        tel.result_text = str(final.get("result") or "")[-4000:]
        tel.session_id = final.get("session_id") or tel.session_id
        if tel.is_error:
            tel.error = f"claude result: {final.get('subtype')}"
    else:
        tel.num_turns = len(seen)
        tel.success = False
        tel.error = "no `result` event (session crashed, timed out or was killed)"
    search_calls = final.get("tool_search_calls") if final is not None else None
    tel.tool_search_calls = (search_calls if type(search_calls) is int and search_calls >= 0
                             else tel.tool_calls.get("ToolSearch"))
    rate = final.get("first_try_valid_call_rate") if final is not None else None
    if type(rate) in (int, float) and 0 <= rate <= 1:
        tel.first_try_valid_call_rate = float(rate)
    tel.input_tokens = usage["input_tokens"]
    tel.output_tokens = usage["output_tokens"]
    tel.cache_read_input_tokens = usage["cache_read_input_tokens"]
    tel.cache_creation_input_tokens = usage["cache_creation_input_tokens"]
    tel.cache_creation_1h_input_tokens = min(one_hour, tel.cache_creation_input_tokens)
    try:
        tel.estimated_cost_usd = pricing.estimate_cost_usd(
            tel.model or model, tel.input_tokens, tel.output_tokens, tel.cache_read_input_tokens,
            tel.cache_creation_input_tokens,
            cache_creation_1h_tokens=tel.cache_creation_1h_input_tokens, fast_mode=fast_mode)
    except (KeyError, ValueError):
        tel.estimated_cost_usd = None
    return tel, {"wasted_turns": wasted, "conflict_signals": conflicts}




def cold_start_prompt(task: models.TaskSpec, i: int, agents: int, ref: str,
                      *, prompt: str | None = None) -> str:
    check = [part.replace("{agents}", str(agents)) for part in task.check_command]
    context = [f"Agent index: {i} (of {agents}).", f"Target ref: {ref}."]
    if check:
        context.append(f"Check command: {shlex.join(check)}")
    return "\n".join(context) + "\n\n" + (task.prompt_for(i) if prompt is None else prompt)
def build_claude_cmd(config: models.EvalConfig, task: models.TaskSpec, prompt: str,
                     extra_args: list[str]) -> list[str]:
    """Headless Claude Code invocation shared by both tracks (only `extra_args` differ)."""
    if config.zero_instructions:
        # Suppress instruction discovery in cold-start runs.
        settings = {"autoMemoryEnabled": False, "claudeMdExcludes": [
            "**/AGENTS.md", "**/CLAUDE.md", "**/CLAUDE.local.md", "**/.claude/rules/**"]}
        extra_args = [*extra_args, "--setting-sources", "", "--settings", json.dumps(settings)]
    return [config.claude_bin, "-p", prompt, "--output-format", "stream-json", "--verbose",
            "--model", config.model, "--max-turns", str(task.max_turns), *extra_args]


def agent_session(config: models.EvalConfig, task: models.TaskSpec, track: str, agent_id: str,
                  prompt: str, cwd: Path, extra_args: list[str],
                  log_path: Path) -> tuple[models.AgentTelemetry, dict[str, int]]:
    """One `claude -p` session -> (telemetry, {wasted_turns, conflict_signals})."""
    timeout = config.timeout_s or task.timeout_s
    out = run_process(build_claude_cmd(config, task, prompt, extra_args), cwd, timeout,
                      log_path=log_path)
    tel, extras = parse_stream_json(out.stdout_lines, agent_id=agent_id, track=track,
                                    task_id=task.task_id, model=config.model,
                                    fast_mode=config.fast_mode)
    tel.exit_code, tel.wall_s = out.exit_code, out.wall_s
    if out.timed_out:
        tel.success, tel.error = False, f"timed out after {timeout:.0f} s"
    elif out.exit_code not in (0, None) and not tel.error:
        tel.success, tel.error = False, f"exit {out.exit_code}: {out.stderr[-500:]}"
    return tel, extras


def run_check(cmd: list[str], cwd: Path, timeout_s: float) -> bool:
    """The task verdict on a local tree: `cmd` exits 0 (no command means not verified)."""
    if not cmd:
        return False
    try:
        proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout_s)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return proc.returncode == 0


def oracle_path(root: Path, relative: str) -> Path:
    path = Path(relative)
    if path.is_absolute() or not path.parts or ".." in path.parts:
        raise ValueError(f"invalid oracle path {relative!r}")
    target = root
    for part in path.parts:
        target = target / part
        if target.is_symlink():
            raise ValueError(f"oracle path crosses a symlink: {relative!r}")
    if root.resolve() not in target.resolve().parents:
        raise ValueError(f"oracle path escapes grading directory: {relative!r}")
    return target


def _inject_files(root: Path, files: dict[str, str], *, overwrite: bool = False) -> None:
    for relative, contents in files.items():
        path = oracle_path(root, relative)
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("wb" if overwrite else "xb") as output:
            output.write(contents.encode("utf-8"))


def _is_test_file(relative: str) -> bool:
    path = Path(relative)
    name = path.name.casefold()
    return (any(part.casefold() in {"test", "tests", "__tests__", "spec", "specs"}
                for part in path.parts[:-1])
            or path.stem.casefold() in {"test", "tests", "spec"}
            or name.startswith(("test_", "test-"))
            or any(marker in name for marker in ("_test.", ".test.", ".spec.", "_spec."))
            or path.stem.endswith(("Test", "Tests", "Spec")))


def _oracle_exit(command: list[str], root: Path, timeout_s: float) -> int:
    if not command:
        raise EvalError("oracle tasks require both oracle_command and p2p_command")
    output = run_process(command, root, timeout_s)
    if output.timed_out or output.exit_code is None or output.exit_code < 0:
        raise EvalError(f"grading command did not complete: {shlex.join(command)}")
    return output.exit_code


def grade_with_oracles(integrated_dir: Path, task: models.TaskSpec,
                       baseline_files: dict[str, str], *,
                       timeout_s: float | None = None) -> models.OracleVerdict:
    """Grade a detached copy and require byte-identical baseline test files."""
    checksums = {name: hashlib.sha256(text.encode("utf-8")).hexdigest()
                 for name, text in task.oracle_files.items()}
    with tempfile.TemporaryDirectory(prefix="ab-eval-grade-") as temporary:
        root = Path(temporary) / "tree"
        shutil.copytree(integrated_dir, root, symlinks=True, ignore=shutil.ignore_patterns(".git"))
        for name in task.oracle_files:
            oracle_path(root, name)
        changed_tests = []
        for name, text in baseline_files.items():
            if _is_test_file(name):
                try:
                    intact = oracle_path(root, name).read_bytes() == text.encode("utf-8")
                except (OSError, ValueError):
                    intact = False
                if not intact:
                    changed_tests.append(name)
        if changed_tests:
            return models.OracleVerdict(
                False, False, False, checksums,
                detail="Baseline tests changed or missing: " + ", ".join(sorted(changed_tests)))
        for path in root.rglob("*"):
            if path.is_symlink() and not path.resolve().is_relative_to(root.resolve()):
                raise ValueError(f"grading symlink escapes the tree: {path.relative_to(root)}")
        p2p_tree = Path(temporary) / "p2p"
        shutil.copytree(root, p2p_tree, symlinks=True)
        _inject_files(root, task.oracle_files)
        budget = timeout_s if timeout_s is not None else task.timeout_s
        p2p = _oracle_exit(task.p2p_command, p2p_tree, budget) == 0
        f2p = _oracle_exit(task.oracle_command, root, budget) == 0
        return models.OracleVerdict(f2p, p2p, True, checksums,
                                    {"f2p": f2p, "p2p": p2p})


def preflight_validate_oracle(task: models.TaskSpec) -> dict:
    """Check baseline discrimination and, when supplied, the reference solution."""
    with tempfile.TemporaryDirectory(prefix="ab-eval-preflight-") as temporary:
        root = Path(temporary) / "baseline"
        write_fixture(task, root, git=False)
        baseline = grade_with_oracles(root, task, task.files)
        result = {"baseline_f2p_failed": not baseline.f2p_passed,
                  "baseline_p2p_passed": baseline.p2p_passed,
                  "oracle_sha256": baseline.oracle_sha256}
        if task.reference_files:
            reference = Path(temporary) / "reference"
            write_fixture(task, reference, git=False)
            _inject_files(reference, task.reference_files, overwrite=True)
            verdict = grade_with_oracles(reference, task, task.files)
            result.update(reference_f2p_passed=verdict.f2p_passed,
                          reference_p2p_passed=verdict.p2p_passed,
                          reference_tests_intact=verdict.existing_tests_intact)
        result["passed"] = all(value for key, value in result.items() if key != "oracle_sha256")
        return result


def _samples(sampler: object, offset_s: float = 0.0) -> list[models.ResourceSample]:
    """The bench Sampler's rows as `ResourceSample`s, shifted onto the track's clock."""
    out = []
    for row in getattr(sampler, "samples", []):
        data = {k: v for k, v in row.items() if v is not None}
        data["t_s"] = round(float(row.get("t_s") or 0.0) + offset_s, 3)
        out.append(models.ResourceSample.from_dict(data))
    return out


def _local_port(url: str | None) -> int | None:
    """Port of a loopback URL (whose `/metrics` the sampler can scrape), else None."""
    if not url:
        return None
    parts = urllib.parse.urlsplit(url)
    if parts.hostname not in ("127.0.0.1", "localhost", "::1"):
        return None
    return parts.port or (443 if parts.scheme == "https" else 80)


def _read_token(path: Path | None) -> str:
    token = Path(path).read_text(encoding="utf-8").strip() if path else os.environ.get("SACE_TOKEN", "")
    if not token:
        raise EvalError("live SACE mode needs a bearer token (sace_token_file or $SACE_TOKEN)")
    return token




def summarize_coordination(events: list[dict], diff: dict,
                           agents: list[models.AgentTelemetry]) -> models.CoordinationSummary:
    """Summarize captured metadata without imputing missing coordination fields."""
    def counts(rows, field):
        return [row[field] for row in rows if type(row.get(field)) is int and row[field] >= 0]

    def p50(samples):
        return sorted(samples)[(len(samples) - 1) // 2] if samples else None

    def rate(numerator, denominator):
        return numerator / denominator if denominator else None

    started, first_commit = {}, {}
    commits = []
    paths = {}
    for event in events:
        tool, session = event.get("tool"), event.get("session_id")
        timestamp = event["ts_ms"]
        if session and tool == "initialize":
            started.setdefault(session, timestamp)
        committed = event.get("committed")
        if committed is True or (committed is None and event.get("ok") is True
                                 and tool in {"commit", "apply_edits", "merge_branches"}):
            commits.append(event)
            if session:
                completed = timestamp + (event.get("duration_ms") or 0)
                first_commit[session] = min(first_commit.get(session, completed), completed)
        path = event.get("two_phase_path")
        if event.get("error_code") == "WriteConflict":
            path = "write_conflict"
        if path in ("fast_forward", "orthogonal", "revalidated", "write_conflict"):
            paths[path] = paths.get(path, 0) + 1

    ttfc = [finished - started[session] for session, finished in first_commit.items()
            if session in started and finished >= started[session]]
    writes = counts([
        {"symbols": event.get("written_symbols", event.get("staged_symbols"))}
        for event in commits
    ], "symbols")
    auto_rebases = sum(counts(commits, "auto_rebase_retries"))
    clean = auto_rebases + sum(event.get("rebase_outcome") == "clean" for event in events)
    conflicted = sum(event.get("rebase_outcome") == "conflict" for event in events)
    shown = sum(counts(events, "sibling_additions_shown"))
    reused = sum(counts(events, "sibling_additions_reused"))
    sgp = [event for event in events if event.get("tool") == "sgp"]
    sgp_saves = counts(sgp, "auto_rebase_retries")
    invalid_sgp = {"invalid_arguments", "invalid_op", "invalid_ref", "bad_step_reference",
                   "unknown_handle", "incomplete_target", "target_not_found", "ambiguous_target",
                   "RPC-32602"}
    valid_outcomes = []
    for event in sgp:
        valid = event.get("first_try_valid")
        if type(valid) is bool:
            valid_outcomes.append(valid)
        elif event.get("error_code") in invalid_sgp:
            valid_outcomes.append(False)
        elif event.get("ok") is True or event.get("sgp_steps"):
            valid_outcomes.append(True)
    agent_rates = [agent.first_try_valid_call_rate for agent in agents
                   if agent.first_try_valid_call_rate is not None]
    valid_rate = (rate(sum(agent_rates), len(agent_rates)) if agent_rates
                  else rate(sum(valid_outcomes), len(valid_outcomes)))
    signals = diff.get("seam_signals")
    consolidation = diff.get("needs_consolidation")
    return models.CoordinationSummary(
        ttfc_p50_ms=p50(ttfc),
        clean_rebase_rate=rate(clean, clean + conflicted),
        sibling_reuse_rate=rate(reused, shown),
        slice_granularity_p50=p50(writes),
        seam_signals_count=len(signals) if isinstance(signals, list) else None,
        needs_consolidation=consolidation if type(consolidation) is bool else None,
        sgp_auto_rebase_saves=sum(counts([event for event in commits if event.get("tool") == "sgp"],
                                        "auto_rebase_retries")) if sgp_saves else None,
        first_try_valid_call_rate=valid_rate,
        mvcc_paths=paths,
    )


def read_coordination_events(path: Path, since_ms: int) -> list[dict]:
    """Read the current JSONL and its rotated predecessor, tolerating partial rows."""
    events = []
    for source in (path.with_name(path.name + ".1"), path):
        try:
            with source.open("rb") as stream:
                for line in stream:
                    try:
                        event = json.loads(line)
                    except (ValueError, UnicodeError):
                        continue
                    if (isinstance(event, dict) and type(event.get("ts_ms")) is int
                            and event["ts_ms"] >= since_ms):
                        events.append(event)
        except FileNotFoundError:
            continue
    return sorted(events, key=lambda event: event["ts_ms"])
class SgpClient:
    """Harness-side calls through the same direct SGP CLI used by Track B agents."""

    def __init__(self, binary: str, cwd: Path, env: dict[str, str]) -> None:
        self.binary = binary
        self.cwd = cwd
        self.env = env

    def tool(self, name: str, args: dict[str, object]) -> dict:
        operations = {"create_branch": "branch", "diff_refs": "diff", "run_tests": "test"}
        step = dict(args, op=operations.get(name, name))
        ref = step.pop("ref", "main")
        if name == "create_branch":
            step["action"] = "create"
        command = [self.binary, "--server", self.env["SACE_URL"], "--repo",
                   self.env["SACE_REPO"], "--token-file", self.env["SACE_TOKEN_FILE"],
                   "--no-tx", "--ref", str(ref), "run"]
        env = dict(os.environ, **self.env)
        env.pop("SACE_TOKEN", None)
        try:
            proc = subprocess.run(command, cwd=self.cwd, env=env,
                                  input=json.dumps({"steps": [step]}), text=True,
                                  capture_output=True, timeout=900)
            reply = json.loads(proc.stdout)
            if proc.returncode or not reply.get("ok"):
                error = reply.get("result", {}).get("error", {})
                if name == "run_tests" and (error.get("detail") or {}).get("passed") is False:
                    return {"passed": False}
                raise EvalError(f"SGP {name} failed: {error}")
            return reply["result"]["steps"][0]["result"]
        except (OSError, subprocess.TimeoutExpired, ValueError, KeyError, IndexError) as error:
            raise EvalError(f"SGP {name}: invalid or missing CLI response") from error


def sgp_server_address(endpoint: str) -> tuple[str, str]:
    """Accept a server origin or a repo-scoped SGP URL."""
    parts = urllib.parse.urlsplit(endpoint)
    if parts.scheme not in {"http", "https"} or not parts.hostname or parts.username:
        raise EvalError("SACE URL must be an HTTP(S) server or repository endpoint")
    match = re.fullmatch(r"/v1/repos/([^/]+)/sgp/?", parts.path)
    if not match and parts.path not in {"", "/"}:
        raise EvalError("SACE URL path must be /v1/repos/{repo}/sgp")
    query = dict(urllib.parse.parse_qsl(parts.query))
    repo = urllib.parse.unquote(match.group(1)) if match else query.get("repo", REPO_ID)
    return f"{parts.scheme}://{parts.netloc}", repo


def record_coordination(result: models.TrackResult, task_id: str, client: SgpClient,
                        ref: str, base_commit: str | None, agents: list[models.AgentTelemetry],
                        work: Path, config: models.EvalConfig, since_ms: int) -> None:
    """Collect the task's seam verdict and available server metadata before teardown."""
    diff = {}
    if base_commit:
        try:
            diff = client.tool("diff_refs", {"from": base_commit, "to": ref, "seam_signals": True})
        except EvalError as error:
            result.notes.append(f"{task_id}: coordination diff unavailable ({error})")
    events = []
    if not config.sace_url or config.sace_metrics_file:
        path = (Path(config.sace_metrics_file).expanduser() if config.sace_url
                else work / "sace-data" / "agent-metrics.jsonl")
        try:
            events = read_coordination_events(path, 0 if config.sace_url else since_ms)
        except OSError as error:
            result.notes.append(f"{task_id}: coordination telemetry unavailable ({error})")
        events = [event for event in events if event.get("client_name") != "ab-eval-harness"
                  and event.get("agent_id") != "ab-eval-harness"]
        if config.sace_url:
            # Shared log: keep unscoped events only for sessions observed on this fresh ref.
            sessions = {event["session_id"] for event in events
                        if event.get("branch") == ref and event.get("session_id")}
            events = [
                event for event in events
                if event.get("branch") == ref
                or (event.get("branch") is None and event.get("session_id") in sessions)
            ]
    if not events:
        result.notes.append(f"{task_id}: no SACE agent telemetry available for coordination")
    score = summarize_coordination(events, diff, agents)
    if score != models.CoordinationSummary():
        result.coordination[task_id] = score



class WorktreeRunner:
    """Track A (`worktree`, baseline): git worktree per agent + sequential merges (see module
    docstring). Conflicting merges spawn a resolver session; `retries` counts them."""

    track = models.TRACK_WORKTREE

    def run(self, config: models.EvalConfig, tasks: list[models.TaskSpec],
            work: Path) -> models.TrackResult:
        bench = _bench()
        result = models.TrackResult(track=self.track, model=config.model, fast_mode=config.fast_mode)
        work.mkdir(parents=True, exist_ok=True)
        extra = list(WORKTREE_AGENT_ARGS)
        sampler = bench.Sampler([work])
        cpu0, t0 = bench.rusage_cpu_s(), time.monotonic()
        sampler.start()
        try:
            for task in tasks:
                self._run_task(config, task, work / task.task_id, extra, result)
        finally:
            sampler.stop()
        result.wall_s = round(time.monotonic() - t0, 3)
        result.cpu_s = round(max(bench.rusage_cpu_s() - cpu0 - sampler.overhead_cpu_s, 0.0), 2)
        result.samples = _samples(sampler)
        return result

    @staticmethod
    def preamble(task: models.TaskSpec, i: int, agents: int) -> str:
        check = shlex.join(task.check_command) if task.check_command else "the project's tests"
        return (f"You are agent {i} of {agents} working in parallel on the same repository. Your "
                f"current directory is your own git worktree on branch `agent-{i}`; the other "
                "agents work on their own branches and an integrator merges every branch into "
                "`main` after you finish. Use the file and shell tools to read, edit and test the "
                f"code. When the task is done and `{check}` passes, commit your work on your "
                "branch with git. Do not switch branches, merge, rebase or push.\n\nTask:\n")

    def _run_task(self, config: models.EvalConfig, task: models.TaskSpec, work: Path,
                  extra: list[str], result: models.TrackResult) -> None:
        t_task = time.monotonic()
        repo, wt_root, logs = work / "repo", work / "worktrees", work / "logs"
        task = fixture_task(task, config)
        base = write_fixture(task, repo)
        wt_root.mkdir(parents=True)
        lock = threading.Lock()
        stats = {"wasted_turns": 0, "autocommits": 0}
        errors: list[str] = []

        def agent(i: int) -> None:
            agent_id = f"agent-{i}"
            try:
                wt = wt_root / agent_id
                _sh(GIT + ["worktree", "add", "-q", "-b", agent_id, str(wt), "main"], cwd=repo)
                prompt = (cold_start_prompt(task, i, config.agents, agent_id)
                          if config.zero_instructions else
                          self.preamble(task, i, config.agents) + task.prompt_for(i))
                tel, extras = agent_session(config, task, self.track, agent_id, prompt, wt, extra,
                                            logs / f"{agent_id}.jsonl")
                dirty = _sh(GIT + ["status", "--porcelain"], cwd=wt).stdout.strip()
                if dirty:  # land what the agent forgot to commit so its work is still merged
                    _sh(GIT + ["add", "-A"], cwd=wt)
                    _sh(GIT + ["commit", "-q", "-m", f"{agent_id}: uncommitted work (harness)"], cwd=wt)
                with lock:
                    result.agents.append(tel)
                    stats["wasted_turns"] += extras["wasted_turns"]
                    stats["autocommits"] += int(bool(dirty))
            except (EvalError, OSError) as e:
                with lock:
                    errors.append(f"{agent_id}: {e}")

        threads = [threading.Thread(target=agent, args=(i,)) for i in range(config.agents)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        for i in range(config.agents):
            branch = f"agent-{i}"
            if _sh(GIT + ["rev-parse", "--verify", "-q", branch], cwd=repo, check=False).returncode:
                continue
            merge = _sh(GIT + ["merge", "--no-edit", "-m", f"merge {branch}", branch], cwd=repo, check=False)
            if merge.returncode != 0:
                result.conflicts += 1
                if config.worktree_resolver:
                    result.retries += 1
                    tel, resolved = self.resolve_merge(config, task, repo, branch, f"resolver-{i}", extra,
                                                       logs / f"resolver-{i}.jsonl", errors)
                    result.agents.append(tel)
                    stats["wasted_turns"] += tel.num_turns
                    result.wasted_turns += tel.num_turns
                    if not resolved:
                        continue
                else:
                    _sh(GIT + ["merge", "--abort"], cwd=repo)
            merged = _sh(GIT + ["merge-base", "--is-ancestor", branch, "HEAD"], cwd=repo, check=False)
            if merged.returncode == 0:
                result.commits += 1
            else:
                errors.append(f"{branch}: never merged into main")
        passed = run_check(task.check_command, repo, config.timeout_s or task.timeout_s)
        result.task_results[task.task_id] = passed
        diff = shortstat(_sh(GIT + ["diff", "--shortstat", base, "HEAD"], cwd=repo, check=False).stdout)
        result.notes.append(
            f"{task.task_id}: check {'passed' if passed else 'FAILED'} after "
            f"{time.monotonic() - t_task:.1f} s; wasted turns {stats['wasted_turns']}; harness "
            f"autocommits {stats['autocommits']}; diff {diff['files_changed']} files "
            f"+{diff['insertions']}/-{diff['deletions']}")
        result.notes += [f"{task.task_id}: {e}" for e in errors]

    @staticmethod
    def resolve_merge(config: models.EvalConfig, task: models.TaskSpec, repo: Path, branch: str,
                      agent_id: str, extra: list[str], log_path: Path,
                      notes: list[str]) -> tuple[models.AgentTelemetry, bool]:
        """Run the worktree resolver, check its edits, then conclude the pending merge."""
        if not (repo / ".git" / "MERGE_HEAD").exists():
            raise EvalError(f"{branch}: merge failed without a pending conflict")
        conflicts = _sh(GIT + ["diff", "--name-only", "--diff-filter=U", "-z"], cwd=repo)
        paths = [path for path in conflicts.stdout.split("\0") if path]
        check = shlex.join(part.replace("{agents}", str(config.agents)) for part in task.check_command)
        check_step = f" Run `{check}`." if check else ""
        prompt = (f"`git merge {branch}` into `main` stopped with conflicts. Resolve the "
                  "conflicted files, preserving both agents' changes where possible. "
                  f"Stage the resolutions.{check_step} Leave the merge pending for the harness "
                  "to check and commit. Do not abort, commit, or switch branches.")
        try:
            tel, _ = agent_session(config, task, models.TRACK_WORKTREE, agent_id, prompt, repo,
                                   extra, log_path)
        except (EvalError, OSError) as error:
            tel = models.AgentTelemetry(
                agent_id, models.TRACK_WORKTREE, task.task_id, model=config.model,
                fast_mode=config.fast_mode, success=False, is_error=True, error=str(error))

        pending = (repo / ".git" / "MERGE_HEAD").exists()
        if paths:
            scope = [] if pending else ["HEAD"]
            markers = _sh(GIT + ["--literal-pathspecs", "grep", "-l", "-E",
                                 "^(<{7,}|[|]{7,}|>{7,}) ", *scope, "--", *paths],
                          cwd=repo, check=False)
            if markers.returncode == 0:
                if pending:
                    _sh(GIT + ["merge", "--abort"], cwd=repo)
                notes.append(f"{branch}: conflict markers left after the resolver")
                tel.success, tel.is_error = False, True
                tel.error = tel.error or notes[-1]
                return tel, False
            if markers.returncode != 1:
                raise EvalError(f"{branch}: could not check for conflict markers: {markers.stderr}")
        if pending:
            if paths:
                _sh(GIT + ["--literal-pathspecs", "add", "-A", "--", *paths], cwd=repo)
            _sh(GIT + ["commit", "-q", "--no-edit"], cwd=repo)
        return tel, True


def mock_stream(rng: random.Random, track: str, agent_id: str, model: str) -> list[str]:
    """A synthetic, deterministic stream-json transcript (same event shapes as `claude -p`)."""
    tools = ([("Bash", {"command": command}) for command in (
        "sgp search feature", "sgp read @s1", "sgp edit @s1", "sgp diff",
        "sgp test", "sgp commit",
    )] if track == models.TRACK_SACE else
        [(name, {}) for name in ("Grep", "Read", "Edit", "Bash", "Bash")])
    keys = ("input_tokens", "output_tokens", "cache_read_input_tokens",
            "cache_creation_input_tokens")
    total = dict.fromkeys(keys, 0)
    lines = [json.dumps({"type": "system", "subtype": "init", "model": model,
                         "session_id": f"mock-{agent_id}"})]
    for n, (name, tool_input) in enumerate([*tools, (None, {})]):
        usage = {"input_tokens": rng.randint(50, 400), "output_tokens": rng.randint(40, 300),
                 "cache_read_input_tokens": rng.randint(2000, 9000),
                 "cache_creation_input_tokens": rng.randint(0, 1500)}
        for key in keys:
            total[key] += usage[key]
        block = ({"type": "tool_use", "id": f"tu_{n}", "name": name, "input": tool_input} if name
                 else {"type": "text", "text": "Done (mock)."})
        lines.append(json.dumps({"type": "assistant", "message": {
            "id": f"msg_{agent_id}_{n}", "content": [block], "usage": usage}}))
        if name:
            failed = rng.random() < 0.1
            lines.append(json.dumps({"type": "user", "message": {"content": [{
                "type": "tool_result", "tool_use_id": f"tu_{n}", "is_error": failed,
                "content": "mock tool error" if failed else "ok"}]}}))
    lines.append(json.dumps({"type": "result", "subtype": "success", "is_error": False,
                             "num_turns": len(tools) + 1, "session_id": f"mock-{agent_id}",
                             "duration_api_ms": rng.randint(5000, 60000),
                             "result": "Done (mock).", "usage": total}))
    return lines


class MockRunner:
    """Offline runner (`EvalConfig.runner == "mock"`): no `claude`, network, git or server.
    Deterministic per (track, task, agents, model); transcripts go through `parse_stream_json`
    (no `total_cost_usd`, so the pricing estimate path is exercised). Clearly flagged as mock."""

    def __init__(self, track: str) -> None:
        if track not in models.ALL_TRACKS:
            raise EvalError(f"unknown track {track!r}")
        self.track = track

    def run(self, config: models.EvalConfig, tasks: list[models.TaskSpec],
            work: Path) -> models.TrackResult:
        result = models.TrackResult(track=self.track, model=config.model, fast_mode=config.fast_mode)
        clock = 0.0
        for task in tasks:
            seed = zlib.crc32(f"{self.track}|{task.task_id}|{config.agents}|{config.model}".encode())
            rng = random.Random(seed)
            task_wall = 0.0
            for i in range(config.agents):
                tel, _ = parse_stream_json(mock_stream(rng, self.track, f"agent-{i}", config.model),
                                           agent_id=f"agent-{i}", track=self.track,
                                           task_id=task.task_id, model=config.model,
                                           fast_mode=config.fast_mode)
                tel.exit_code, tel.wall_s = 0, round(rng.uniform(15.0, 90.0), 3)
                result.agents.append(tel)
                task_wall = max(task_wall, tel.wall_s)
            conflicts = rng.randint(0, max(config.agents - 1, 0))
            result.conflicts += conflicts
            result.retries += conflicts
            result.commits += config.agents
            result.task_results[task.task_id] = True
            for k in range(int(task_wall // 5) + 1):
                result.samples.append(models.ResourceSample(
                    t_s=round(clock + 5.0 * k, 3), rss_mb=round(rng.uniform(150, 900), 2),
                    cpu_pct=round(rng.uniform(5, 250), 1), tree_cpu_s=round(clock * 0.5 + k, 2),
                    procs=rng.randint(3, 8 + 2 * config.agents),
                    mem_pressure_pct=round(rng.uniform(20, 60), 1),
                    disk_mb=round(rng.uniform(5, 50) * config.agents, 2),
                    server_rss_mb=round(rng.uniform(60, 200), 2) if self.track == models.TRACK_SACE else None))
            clock += task_wall
        result.wall_s = round(clock, 3)
        result.cpu_s = round(clock * 0.6, 2)
        result.notes.append("MOCK runner: synthetic, deterministic telemetry (not real agent data)")
        return result


class SaceRunner:
    """Track B (`sace`, candidate): agents use the direct SGP CLI on a shared ref."""

    track = models.TRACK_SACE

    def __init__(self, server_bin: str | None = None, build: bool = False, workers: int = 4,
                 adapters: list[str] | None = None) -> None:
        self.server_bin, self.build, self.workers = server_bin, build, workers
        self._configured_adapters = list(adapters or [])
        self._adapter_overrides = os.environ.get("SACE_AB_ADAPTERS", "").split(";")
        self.adapters = self._adapters_for(server_bin)

    def _adapters_for(self, server_bin: str | None) -> list[str]:
        import shutil

        specs = list(self._configured_adapters)
        if not specs:
            specs = ["python=builtin", "typescript=builtin", "sfc=builtin",
                     "config=builtin", "markdown=builtin"]
            server = server_bin or shutil.which("sace-server")
            rust = None
            if server:
                sibling = Path(server).resolve().with_name("sace-adapter-rs")
                rust = shutil.which(str(sibling))
            rust = rust or shutil.which("sace-adapter-rs")
            if rust:
                specs.append(f"rust={Path(rust).resolve()}")
        by_language = {}
        for spec in (*specs, *self._adapter_overrides):
            if spec.strip():
                language, sep, command = spec.strip().partition("=")
                by_language[language.strip()] = f"{language.strip()}{sep}{command.strip()}"
        return list(by_language.values())

    def run(self, config: models.EvalConfig, tasks: list[models.TaskSpec],
            work: Path) -> models.TrackResult:
        bench = _bench()
        result = models.TrackResult(track=self.track, model=config.model, fast_mode=config.fast_mode)
        result.notes.append("direct SGP; server "
                            f"{'live ' + config.sace_url if config.sace_url else 'ephemeral'}")
        work.mkdir(parents=True, exist_ok=True)
        cpu0, t0 = bench.rusage_cpu_s(), time.monotonic()
        overhead = 0.0
        for task in tasks:
            overhead += self._run_task(config, task, work / task.task_id, bench, result, t0)
        result.wall_s = round(time.monotonic() - t0, 3)
        result.cpu_s = round(max(bench.rusage_cpu_s() - cpu0 - overhead, 0.0), 2)
        return result

    @staticmethod
    def preamble(task: models.TaskSpec, i: int, agents: int, ref: str) -> str:
        check = (f" Check with `sgp test -- {shlex.join(task.check_command)}`."
                 if task.check_command else "")
        return (f"Agent {i} of {agents}. Use Bash only to run `sgp` on ref `{ref}`. "
                "Use `sgp search` and `sgp read` to find code, then stage changes with `sgp edit`."
                f"{check} Commit with `sgp commit`. If blocked, rebase with `sgp tx rebase`."
                "\n\n")


    def _boot(self, task: models.TaskSpec, work: Path, bench, port: int):
        try:
            server_bin = str(bench.find_server_bin(self.server_bin, self.build))
        except bench.BenchError as e:
            raise EvalError(str(e)) from e
        repo, data, tmp = work / "repo", work / "sace-data", work / "server-tmp"
        write_fixture(task, repo, git=False)
        tmp.mkdir(parents=True)
        tokens = []
        for who in [f"agent-{i}" for i in range(task_agents(work))] + ["ab-eval-harness"]:
            out = _sh([server_bin, "token", "create", "--data-dir", str(data), "--agent", who,
                       "--role", "admin", "--repo", REPO_ID], cwd=work)
            tokens.append(json.loads(out.stdout)["token"])
        register = [server_bin, "repo", "register", "--data-dir", str(data), "--id", REPO_ID,
                    "--root", str(repo), "--import", "--agent", "ab-eval-import"]
        for adapter in self._adapters_for(server_bin):
            register += ["--adapter", adapter]
        _sh(register, cwd=work)
        with (work / "server.log").open("wb") as log:
            server = subprocess.Popen(
                [server_bin, "serve", "--bind", f"127.0.0.1:{port}", "--data-dir", str(data),
                 "--insecure-http", "--workers", str(self.workers)],
                stdout=log, stderr=subprocess.STDOUT,
                env=dict(os.environ, TMPDIR=str(tmp),
                         SACE_TELEMETRY_PATH=str((data / "agent-metrics.jsonl").resolve())))
        deadline = time.monotonic() + 60
        while True:
            try:
                socket.create_connection(("127.0.0.1", port), timeout=1).close()
                break
            except OSError:
                if server.poll() is not None or time.monotonic() > deadline:
                    if server.poll() is None:
                        server.kill()
                    server.wait()
                    raise EvalError("sace-server did not start: "
                                    + (work / "server.log").read_text()[-2000:]) from None
                time.sleep(0.05)
        return f"http://127.0.0.1:{port}/v1/repos/{REPO_ID}/sgp", tokens[:-1], tokens[-1], server

    def _run_task(self, config: models.EvalConfig, task: models.TaskSpec, work: Path, bench,
                  result: models.TrackResult, t_track0: float) -> float:
        """Run one task; returns the sampler's own CPU overhead (excluded from cpu_s)."""
        task = fixture_task(task, config)
        work.mkdir(parents=True, exist_ok=True)
        from . import fixtures

        workspace = models.TrackWorkspace(self.track, task.task_id, work / "repo",
                                          extra={"work_dir": str(work)})
        live = bool(config.sace_url)
        port = None if live else bench.free_port()
        sampler = bench.Sampler([] if live else [work],
                                metrics_port=_local_port(config.sace_url) if live else port)
        t_task = time.monotonic()
        telemetry_since_ms = time.time_ns() // 1_000_000
        first_agent = len(result.agents)
        sampler.start()
        errors: list[str] = []
        diff = None
        try:
            token = _read_token(config.sace_token_file) if live else None
            fixtures.prepare_sace(workspace, task, config, port=port, live_token=token,
                                  boot=lambda: self._boot(task, work, bench, port))
            client = fixtures.sace_client(workspace)
            ref = workspace.extra["ref"]
            base_commit = workspace.extra["base_commit"]
            lock = threading.Lock()

            def agent(i: int) -> None:
                agent_id = f"agent-{i}"
                try:
                    output = run_agent(config, workspace, task, i)
                    metrics = stream_parser.parse_lines(output.stdout_lines)
                    tel = stream_parser.to_agent_telemetry(
                        metrics, agent_id=agent_id, track=self.track, task_id=task.task_id,
                        model=config.model, fast_mode=config.fast_mode, runner_output=output)
                    with lock:
                        result.agents.append(tel)
                        result.conflicts += metrics.conflicts
                        result.retries += metrics.rebases
                except (EvalError, OSError) as e:
                    with lock:
                        errors.append(f"{agent_id}: {e}")

            threads = [threading.Thread(target=agent, args=(i,)) for i in range(config.agents)]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
            record_coordination(result, task.task_id, client, ref, base_commit,
                                result.agents[first_agent:], work, config, telemetry_since_ms)
            passed = False
            if task.check_command:
                check = client.tool("run_tests", {"ref": ref, "command": task.check_command[0],
                                                  "args": task.check_command[1:],
                                                  "timeout_ms": 300000})
                passed = bool(check.get("passed"))
            result.task_results[task.task_id] = passed
            result.commits += fixtures.count_sace_commits(workspace)["commits"]
            if not live:
                diff = self._diff(client, task, work, ref, base_commit, errors)
        except EvalError as e:
            errors.append(str(e))
            result.task_results.setdefault(task.task_id, False)
        finally:
            sampler.stop()
            fixtures.stop_server(workspace)
        result.samples += _samples(sampler, offset_s=t_task - t_track0)
        verdict = "passed" if result.task_results.get(task.task_id) else "FAILED"
        diff_text = (f"diff {diff['files_changed']} files +{diff['insertions']}/-{diff['deletions']}"
                     if diff else "diff n/a")
        result.notes.append(f"{task.task_id}: check {verdict} after {time.monotonic() - t_task:.1f} s; "
                            f"{diff_text}")
        result.notes += [f"{task.task_id}: {e}" for e in errors]
        return sampler.overhead_cpu_s

    @staticmethod
    def _diff(client: SgpClient, task: models.TaskSpec, work: Path, ref: str,
              base_commit: str | None, errors: list[str]) -> dict[str, int] | None:
        """Diff minimality: surgical `export_git` of `ref` onto a git copy of the fixture."""
        export = work / "export"
        base = write_fixture(task, export)
        try:
            client.tool("export_git", {"out_dir": str(export), "ref": ref, "surgical": True,
                                       "base_ref": base_commit, "base_dir": str(export)})
        except EvalError as e:
            errors.append(f"export_git: {e}")
            return None
        _sh(GIT + ["add", "-A"], cwd=export)
        return shortstat(_sh(GIT + ["diff", "--cached", "--shortstat", base], cwd=export).stdout)


def task_agents(work: Path) -> int:
    """Agent count recorded for a SACE task work dir (tokens are minted one per agent)."""
    try:
        return max(int((work / ".agents").read_text(encoding="utf-8").strip()), 1)
    except (OSError, ValueError):
        return 1


def get_runner(track: str, config: models.EvalConfig, **sace_opts: object):
    """The runner for `track` under `config.runner` (`claude` or `mock`)."""
    if config.runner == "mock":
        return MockRunner(track)
    if config.runner != "claude":
        raise EvalError(f"unknown runner {config.runner!r}; choose from {', '.join(models.RUNNERS)}")
    if track == models.TRACK_WORKTREE:
        return WorktreeRunner()
    if track == models.TRACK_SACE:
        return SaceRunner(**sace_opts)
    raise EvalError(f"unknown track {track!r}; choose from {', '.join(models.ALL_TRACKS)}")


def run_tracks(config: models.EvalConfig, tasks: list[models.TaskSpec], work: Path,
               **sace_opts: object) -> list[models.TrackResult]:
    """Run every track of `config.tracks` over `tasks`; a harness failure becomes that track's
    `error` (the other track still runs) instead of aborting the eval."""
    results = []
    for track in config.tracks:
        try:
            runner = get_runner(track, config, **sace_opts)
            results.append(runner.run(config, tasks, Path(work) / track))
        except EvalError as e:
            results.append(models.TrackResult(track=track, model=config.model,
                                              fast_mode=config.fast_mode, error=str(e)))
    return results


def run_agent(config: models.EvalConfig, workspace: models.TrackWorkspace, task: models.TaskSpec,
              agent_index: int) -> models.RunnerOutput:
    """Per-agent harness contract of `scripts/ab_agent_eval.py`: one session of `task` on the
    `workspace` that `fixtures.prepare_track` built, returning the raw transcript.

    `mock`: a deterministic synthetic stream-json transcript seeded per (track, task, agent,
    model); no process, git or server. `claude`: one headless `claude -p` session. Worktree
    track: in the agent's own worktree with built-in file and shell tools. SACE track: in a
    scratch directory with a dedicated SGP session on the shared ref.
    A per-agent prompt in `workspace.extra["agent_prompts"]` overrides `task.prompt_for`.
    """
    agent_id = f"agent-{agent_index}"
    prompts = workspace.extra.get("agent_prompts") or []
    prompt = prompts[agent_index] if agent_index < len(prompts) else task.prompt_for(agent_index)
    if config.runner == "mock":
        t0 = time.monotonic()
        seed = zlib.crc32(f"{workspace.track}|{task.task_id}|{agent_index}|{config.model}".encode())
        lines = mock_stream(random.Random(seed), workspace.track, agent_id, config.model)
        return models.RunnerOutput(exit_code=0, stdout_lines=lines,
                                   wall_s=round(time.monotonic() - t0, 3))
    if config.runner != "claude":
        raise EvalError(f"unknown runner {config.runner!r}; choose from {', '.join(models.RUNNERS)}")
    # The preambles quote the check command: fill task 1's `{agents}` placeholder first.
    check = [part.replace("{agents}", str(config.agents)) for part in task.check_command]
    if check != task.check_command:
        task = models.TaskSpec.from_dict(dict(task.to_dict(), check_command=check))
    agent_env = workspace.env
    if workspace.track == models.TRACK_WORKTREE:
        extra = list(WORKTREE_AGENT_ARGS)
        cwd = workspace.agent_dir(agent_index)
        ref = agent_id
        if not config.zero_instructions:
            full_prompt = WorktreeRunner.preamble(task, agent_index, config.agents) + prompt
    elif workspace.track == models.TRACK_SACE:
        agent_envs = workspace.extra.get("sgp_envs", [])
        if agent_index >= len(agent_envs):
            raise EvalError(f"SACE workspace has no SGP session for {agent_id}")
        cwd = workspace.agent_dir(agent_index)
        ref = workspace.extra["ref"]
        agent_env = agent_envs[agent_index]
        extra = list(SACE_AGENT_ARGS)
        if not config.zero_instructions:
            full_prompt = SaceRunner.preamble(task, agent_index, config.agents, ref) + prompt
    else:
        raise EvalError(f"unknown track {workspace.track!r}; choose from {', '.join(models.ALL_TRACKS)}")
    if config.zero_instructions:
        full_prompt = cold_start_prompt(task, agent_index, config.agents, ref, prompt=prompt)
    log_dir = Path(workspace.extra.get("log_dir") or workspace.root.parent / "logs")
    env = dict(os.environ, **agent_env) if agent_env else None
    if workspace.extra.get("sgp_envs") and env is not None:
        env.pop("SACE_TOKEN", None)
    return run_process(build_claude_cmd(config, task, full_prompt, extra), cwd,
                       config.timeout_s or task.timeout_s, env=env,
                       log_path=log_dir / f"{workspace.track}-{task.task_id}-{agent_id}.jsonl")
