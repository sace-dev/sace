"""Task registry and per-track workspaces of the A/B LLM-agent eval (issue #37).

Implements the Wave-2 `fixtures` contract of `scripts/ab_agent_eval.py`:

  load_tasks(names) -> list[TaskSpec]                 tasks 1-4 (None = all; ids or task1..task4)
  prepare_track(track, task, config, work_dir) -> TrackWorkspace
  finalize_track(workspace, task, config) -> {"commits", "conflicts", "retries"}
  verify_task(workspace, task, config) -> bool
  teardown_track(workspace, config) -> None

Tasks (each module is also a standalone generate / grade / selftest CLI):
  task1_same_file          N agents add one function + test each to shared Rust / TS / Python files
  task2_refactor           cross-file signature refactor, seven call styles and a decoy
  task3_bughunt            large-repo bug hunt with a hidden compensating caller
  task4_polyglot_contract  atomic `Order` contract v1 -> v2 across Rust + TypeScript + Python

Runner `mock` (offline): both tracks only write the fixture to `<work_dir>/repo` (no git, server
or toolchains). `finalize_track` reports deterministic synthetic integration stats and
`verify_task` checks that the fixture landed byte-exact, so the CLI -> results.json -> report.md
pipeline runs anywhere; the numbers say nothing about real agents.

Runner `claude`:
  worktree  `repo` is a git repo on `main` plus one `git worktree` / branch `agent-<i>` per agent.
            `finalize_track` commits leftovers, then merges the branches into `main` in agent
            order; a conflicting merge is aborted and counted (no resolver session).
            `verify_task` grades `repo` with the task's own grader.
  sace      an ephemeral `sace-server` per task (fixture imported, one bearer token per agent;
            `runners.SaceRunner._boot`) or, with `EvalConfig.sace_url`, a fresh
            `ab-eval/<task>-<ts>` branch of a live server. Each agent gets a separate SGP session and scratch cwd.
            `finalize_track` counts the commits on the ref; `verify_task` exports the ref
            for local grading (ephemeral), or runs
            the task's check command through `run_tests` (live).

Stdlib only.
"""
from __future__ import annotations
import os
import random
import shlex
import shutil
import signal
import subprocess
import time
import urllib.parse
import uuid
import zlib
from pathlib import Path
from typing import Callable
if __package__ == "fixtures":  # unittest discovery can import this as a top-level package.
    from scripts.ab_eval import models, runners
    from scripts.ab_eval.fixtures import (
        task1_same_file, task2_refactor, task3_bughunt, task4_polyglot, task5_shared_interface,
    )
else:
    from .. import models, runners
    from . import (
        task1_same_file, task2_refactor, task3_bughunt, task4_polyglot, task5_shared_interface,
    )


TASK3_ID = "task3_bughunt"


# Short names accepted by `--tasks` next to the full task ids.
TASK_ALIASES = {
    "task1": task1_same_file.TASK_ID,
    "task2": task2_refactor.TASK_ID,
    "task3": TASK3_ID,
    "task4": task4_polyglot.TASK_ID,
    "task5": task5_shared_interface.TASK_ID,
}


TASK3_AGENT_NOTE = (
    "\nYou are agent {agent_index}. Other agents may be working on this same repository at the "
    "same time.\n"
)


def build_task1() -> models.TaskSpec:
    """Task 1 via its own hook; `{agents}` in `check_command` is filled per run."""
    return models.TaskSpec.from_dict(task1_same_file.build_task().to_dict())


def build_task2() -> models.TaskSpec:
    """Task 2 via its own hook; per-agent ownership prompts are added by `prepare_track`."""
    return models.TaskSpec.from_dict(task2_refactor.task_spec())


def task3_fixture() -> tuple[dict[str, str], dict]:
    """Task 3's default fixture: (repo files, answer key). The key never enters the repo."""
    return task3_bughunt.build_fixture(task3_bughunt.DEFAULT_REPO_FILES,
                                       task3_bughunt.DEFAULT_SEED, False)


def build_task3() -> models.TaskSpec:
    """Task 3 (no TaskSpec hook of its own): TASK.md is the prompt, the visible suite the check;
    `verify_task` runs the full grader against the in-memory answer key."""
    files, _ = task3_fixture()
    return models.TaskSpec(
        task_id=TASK3_ID,
        title="Large-repo bug hunt: half-up proration fix plus its hidden compensating caller",
        prompt=files["TASK.md"] + TASK3_AGENT_NOTE,
        files=files,
        check_command=["python3", "-m", "unittest", "discover", "-s", "tests", "-t", "."],
        timeout_s=1200.0,
        max_turns=60,
        tags=["bughunt", "large-repo", "python", "task3"],
    )


def build_task4() -> models.TaskSpec:
    """Task 4 via its own hook (`check_command` = its grader on the checkout)."""
    return models.TaskSpec.from_dict(task4_polyglot.task_spec())


def verify_task1(tree: Path, config: models.EvalConfig) -> bool:
    return task1_same_file.verify(tree, config.agents)


def verify_task2(tree: Path, config: models.EvalConfig) -> bool:
    fx = task2_refactor.build_fixture(task2_refactor.DEFAULT_SEED, task2_refactor.DEFAULT_CALLERS,
                                      task2_refactor.DEFAULT_FILLER, 1)
    return bool(task2_refactor.grade_repo(tree, fx, None, 120.0)["pass"])


def verify_task3(tree: Path, config: models.EvalConfig) -> bool:
    _, key = task3_fixture()
    return task3_bughunt.grade_repo(tree, key)["verdict"] == "pass"


def verify_task4(tree: Path, config: models.EvalConfig) -> bool:
    return bool(task4_polyglot.grade(tree, toolchains="auto")["passed"])


# task_id -> (TaskSpec builder, grader of a finished checkout), in `--list-tasks` order.
TASKS: dict[str, tuple[Callable[[], models.TaskSpec], Callable[[Path, models.EvalConfig], bool]]] = {
    task1_same_file.TASK_ID: (build_task1, verify_task1),
    task2_refactor.TASK_ID: (build_task2, verify_task2),
    TASK3_ID: (build_task3, verify_task3),
    task4_polyglot.TASK_ID: (build_task4, verify_task4),
    task5_shared_interface.TASK_ID: (task5_shared_interface.build_task, task5_shared_interface.verify),
}


def resolve_task_id(name: str) -> str:
    """Full task id for an id or alias; KeyError naming the known tasks otherwise."""
    key = TASK_ALIASES.get(name.strip(), name.strip())
    if key not in TASKS:
        raise KeyError(f"unknown task {name!r}; known: {', '.join(TASKS)} "
                       f"(or {', '.join(TASK_ALIASES)})")
    return key


def load_tasks(names: list[str] | None = None) -> list[models.TaskSpec]:
    """The selected tasks in the order given (None or empty = all), duplicates dropped."""
    ids = [resolve_task_id(name) for name in names] if names else list(TASKS)
    tasks: list[models.TaskSpec] = []
    for task_id in dict.fromkeys(ids):
        tasks.append(TASKS[task_id][0]())
    return tasks


def check_command_for(task: models.TaskSpec, config: models.EvalConfig) -> list[str]:
    """`task.check_command` with the `{agents}` placeholder (task 1) filled in."""
    return [part.replace("{agents}", str(config.agents)) for part in task.check_command]


def agent_prompts(task: models.TaskSpec, agents: int) -> list[str] | None:
    """Per-agent prompts that need the agent count (task 2: disjoint file ownership), else None
    (every agent gets `task.prompt_for(i)`)."""
    if task.task_id != task2_refactor.TASK_ID or agents < 2:
        return None
    try:
        fx = task2_refactor.build_fixture(task2_refactor.DEFAULT_SEED,
                                          task2_refactor.DEFAULT_CALLERS,
                                          task2_refactor.DEFAULT_FILLER, agents)
    except task2_refactor.FixtureError:
        return None
    if fx["old"] != task.files:  # a non-default task 2: keep the shared prompt
        return None
    return [agent["prompt"] for agent in fx["agents"]]


def stop_server(workspace: models.TrackWorkspace) -> None:
    """Stop the ephemeral `sace-server` of a workspace, if it still runs."""
    server = workspace.extra.pop("server", None)
    if server is None or server.poll() is not None:
        return
    server.send_signal(signal.SIGTERM)
    try:
        server.wait(timeout=20)
    except subprocess.TimeoutExpired:
        server.kill()
        server.wait()


def sace_client(workspace: models.TrackWorkspace) -> runners.SgpClient:
    return runners.SgpClient(workspace.extra["sgp_bin"], Path(workspace.extra["work_dir"]),
                             workspace.extra["sgp_harness_env"])


def prepare_worktrees(workspace: models.TrackWorkspace, task: models.TaskSpec,
                      config: models.EvalConfig) -> None:
    """`repo` as a git repo on `main` plus one worktree / branch `agent-<i>` per agent."""
    work_dir = Path(workspace.extra["work_dir"])
    workspace.extra["base_commit"] = runners.write_fixture(task, workspace.root, git=True)
    worktrees = work_dir / "worktrees"
    worktrees.mkdir()
    for i in range(config.agents):
        path = worktrees / f"agent-{i}"
        runners._sh(runners.GIT + ["worktree", "add", "-q", "-b", f"agent-{i}", str(path), "main"],
                    cwd=workspace.root)
        workspace.agent_dirs.append(path)


def prepare_sace(workspace: models.TrackWorkspace, task: models.TaskSpec,
                 config: models.EvalConfig, *, port: int | None = None, live_token: str | None = None,
                 boot: Callable[[], tuple[str, list[str], str, subprocess.Popen]] | None = None) -> None:
    """Set up a shared ref and isolated SGP sessions on an ephemeral or live server."""
    if config.sace_mode != "sgp-cli":
        raise runners.EvalError("the SACE track requires --sace-mode sgp-cli")
    work_dir = Path(workspace.extra["work_dir"])
    live = bool(config.sace_url)
    if live:
        token = live_token or runners._read_token(config.sace_token_file)
        endpoint, tokens, harness_token = config.sace_url, [token] * config.agents, token
        workspace.root.mkdir(parents=True, exist_ok=True)
        parts = urllib.parse.urlsplit(config.sace_url)
        if runners._local_port(config.sace_url):
            workspace.sace_metrics_url = f"{parts.scheme}://{parts.netloc}"
    else:
        bench = runners._bench()
        port = port if port is not None else bench.free_port()
        (work_dir / ".agents").write_text(str(config.agents), encoding="utf-8")
        if boot is None:
            runner = runners.SaceRunner(server_bin=shutil.which("sace-server"))
            endpoint, tokens, harness_token, server = runner._boot(task, work_dir, bench, port)
        else:
            endpoint, tokens, harness_token, server = boot()
        workspace.extra["server"] = server
        workspace.sace_metrics_url = f"http://127.0.0.1:{port}"
        workspace.disk_paths = [work_dir / "sace-data"]
    workspace.sace_url = endpoint
    workspace.sace_token_file = config.sace_token_file
    workspace.extra["live"] = live
    prepare_sgp_agents(workspace, config, tokens, harness_token)
    client = sace_client(workspace)
    workspace.extra["telemetry_since_ms"] = time.time_ns() // 1_000_000
    ref = "main"
    if live:
        ref = f"ab-eval/{task.task_id}-{time.time_ns()}"
        client.tool("create_branch", {"name": ref, "from_ref": "main"})
    workspace.extra["ref"] = ref
    workspace.extra["base_commit"] = client.tool("head", {"ref": ref}).get("commit_id")
    for env in workspace.extra["sgp_envs"]:
        env["SACE_AB_REF"] = ref


def prepare_sgp_agents(workspace: models.TrackWorkspace, config: models.EvalConfig,
                       tokens: list[str], harness_token: str) -> None:
    work_dir = Path(workspace.extra["work_dir"])
    origin, repo = runners.sgp_server_address(workspace.sace_url)
    binary = shutil.which(config.sgp_bin)
    if not binary:
        raise runners.EvalError(f"sgp executable not found: {config.sgp_bin}")
    binary = str(Path(binary).resolve())
    session_prefix = uuid.uuid4().hex
    token_dir = work_dir / "tokens"
    token_dir.mkdir(mode=0o700)

    def session_env(agent: str, token: str) -> dict[str, str]:
        token_file = token_dir / agent
        fd = os.open(token_file, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            stream.write(token + "\n")
        return {"SACE_URL": origin, "SACE_REPO": repo, "SACE_TOKEN_FILE": str(token_file),
                "SACE_AGENT": agent, "SACE_SGP_SESSION": f"{session_prefix}-{agent}"}

    harness_env = session_env("ab-eval-harness", harness_token)
    workspace.extra.update(sgp_bin=binary, sgp_harness_env=harness_env)
    bin_dir = work_dir / "bin"
    bin_dir.mkdir()
    shim = bin_dir / "sgp"
    shim.write_text(
        '#!/bin/sh\n'
        f'if [ "$1" = hook-guard ]; then exec {shlex.quote(binary)} "$@"; fi\n'
        f'exec {shlex.quote(binary)} --server "$SACE_URL" --repo "$SACE_REPO" '
        '--token-file "$SACE_TOKEN_FILE" --session "$SACE_SGP_SESSION" '
        '--ref "$SACE_AB_REF" "$@"\n', encoding="utf-8")
    shim.chmod(0o700)
    envs = []
    workspace.extra["sgp_envs"] = envs
    for i, token in enumerate(tokens):
        agent = f"agent-{i}"
        cwd = work_dir / "agent-cwd" / agent
        cwd.mkdir(parents=True)
        workspace.agent_dirs.append(cwd)
        envs.append(dict(session_env(agent, token),
                         PATH=str(bin_dir) + os.pathsep + os.environ.get("PATH", os.defpath)))
        if not config.zero_instructions:
            (cwd / "AGENTS.md").write_text(
                "# SGP workflow\n\nUse Bash to run sgp search, read, edit, test and commit. "
                "Each agent has a separate SGP session on the shared ref. "
                "Use sgp hook-guard as a PreToolUse hook in SACE-managed checkouts.\n",
                encoding="utf-8")


def prepare_track(track: str, task: models.TaskSpec, config: models.EvalConfig,
                  work_dir: Path) -> models.TrackWorkspace:
    """Build the (track, task) workspace under a new or empty `work_dir` (see module docstring)."""
    if track not in models.ALL_TRACKS:
        raise ValueError(f"unknown track {track!r}; choose from {', '.join(models.ALL_TRACKS)}")
    work_dir = Path(work_dir).resolve()
    if work_dir.exists() and any(work_dir.iterdir()):
        raise ValueError(f"work dir {work_dir} is not empty")
    work_dir.mkdir(parents=True, exist_ok=True)
    workspace = models.TrackWorkspace(track=track, task_id=task.task_id, root=work_dir / "repo",
                                      disk_paths=[work_dir])
    workspace.extra.update(work_dir=str(work_dir), log_dir=str(work_dir / "logs"),
                           mode=config.runner)
    task = runners.fixture_task(task, config)
    prompts = agent_prompts(task, config.agents)
    if prompts:
        workspace.extra["agent_prompts"] = prompts
    try:
        if config.runner == "mock":
            runners.write_fixture(task, workspace.root, git=False)
        elif track == models.TRACK_WORKTREE:
            prepare_worktrees(workspace, task, config)
        else:
            prepare_sace(workspace, task, config)
    except BaseException:
        stop_server(workspace)
        raise
    return workspace


def mock_stats(workspace: models.TrackWorkspace, task: models.TaskSpec,
               config: models.EvalConfig) -> dict[str, int]:
    """Synthetic, deterministic integration stats of the mock runner (not real agent data)."""
    seed = zlib.crc32(f"{workspace.track}|{task.task_id}|{config.agents}|{config.model}".encode())
    conflicts = random.Random(seed).randint(0, max(config.agents - 1, 0))
    return {"commits": config.agents, "conflicts": conflicts, "retries": conflicts}


def merge_worktrees(workspace: models.TrackWorkspace, task: models.TaskSpec,
                    config: models.EvalConfig) -> dict[str, int]:
    """Commit agent leftovers and integrate the branches into `main` in agent order."""
    git, repo = runners.GIT, workspace.root
    notes = workspace.extra.setdefault("notes", [])
    resolvers = workspace.extra.setdefault("resolver_agents", [])
    commits = conflicts = retries = wasted_turns = 0
    for i, worktree in enumerate(workspace.agent_dirs):
        branch = f"agent-{i}"
        if runners._sh(git + ["status", "--porcelain"], cwd=worktree, check=False).stdout.strip():
            runners._sh(git + ["add", "-A"], cwd=worktree)
            runners._sh(git + ["commit", "-q", "-m", f"{branch}: uncommitted work (harness)"],
                        cwd=worktree)
            notes.append(f"{branch}: harness committed leftover changes")
        ahead = runners._sh(git + ["rev-list", "--count", f"HEAD..{branch}"], cwd=repo,
                            check=False).stdout.strip()
        if ahead in ("", "0"):
            continue
        merge = runners._sh(git + ["merge", "--no-edit", "-m", f"merge {branch}", branch],
                            cwd=repo, check=False)
        if merge.returncode != 0:
            conflicts += 1
            if not (repo / ".git" / "MERGE_HEAD").exists():
                raise runners.EvalError(f"{branch}: merge failed: {merge.stderr}")
            if not config.worktree_resolver:
                runners._sh(git + ["merge", "--abort"], cwd=repo)
                notes.append(f"{branch}: merge conflict, resolver disabled")
                continue
            extra = list(runners.WORKTREE_AGENT_ARGS)
            log_dir = Path(workspace.extra.get("log_dir") or repo.parent / "logs")
            agent_id = f"resolver-{i}"
            tel, resolved = runners.WorktreeRunner.resolve_merge(
                config, task, repo, branch, agent_id, extra, log_dir / f"{agent_id}.jsonl", notes)
            resolvers.append(tel)
            retries += 1
            wasted_turns += tel.num_turns
            if not resolved:
                continue
            merged = runners._sh(git + ["merge-base", "--is-ancestor", branch, "HEAD"],
                                 cwd=repo, check=False)
            if merged.returncode != 0:
                notes.append(f"{branch}: branch left out after the resolver")
                tel.success, tel.is_error = False, True
                tel.error = tel.error or notes[-1]
                continue
        commits += 1
    return {"commits": commits, "conflicts": conflicts, "retries": retries,
            "wasted_turns": wasted_turns}


def count_sace_commits(workspace: models.TrackWorkspace) -> dict[str, int]:
    """Commits that landed on the task's ref since `prepare_track` (conflicts / retries are in
    each agent's transcript, not on the server)."""
    client = sace_client(workspace)
    pending = [workspace.extra["ref"]]
    seen = set()
    base = workspace.extra["base_commit"]
    while pending:
        ref = pending.pop()
        if ref == base or ref in seen:
            continue
        head = client.tool("head", {"ref": ref})
        commit = head["commit_id"]
        if commit != base and commit not in seen:
            seen.add(commit)
            pending.extend(head.get("parents", []))
    return {"commits": len(seen), "conflicts": 0, "retries": 0}


def finalize_track(workspace: models.TrackWorkspace, task: models.TaskSpec,
                   config: models.EvalConfig) -> dict[str, int]:
    """Integrate the agents' work: {"commits", "conflicts", "retries"} for the track totals."""
    if config.runner == "mock":
        return mock_stats(workspace, task, config)
    if workspace.track == models.TRACK_WORKTREE:
        return merge_worktrees(workspace, task, config)
    return count_sace_commits(workspace)


def fixture_intact(root: Path, task: models.TaskSpec) -> bool:
    """Every fixture file exists under `root` with exactly its generated bytes."""
    try:
        return all((root / rel).read_bytes() == text.encode("utf-8")
                   for rel, text in task.files.items())
    except OSError:
        return False


def export_sace_ref(workspace: models.TrackWorkspace) -> Path:
    """Project the shared ref onto the harness filesystem for local grading."""
    export = Path(workspace.extra["work_dir"]) / "export"
    export.mkdir()
    sace_client(workspace).tool("export_git", {
        "out_dir": str(export), "ref": workspace.extra["ref"]})
    if not any(export.iterdir()):
        raise runners.EvalError("SGP export is unavailable on the harness filesystem")
    return export


def verify_task(workspace: models.TrackWorkspace, task: models.TaskSpec,
                config: models.EvalConfig) -> bool:
    """Did the integrated result pass the task? Mock: the fixture landed intact."""
    task = runners.fixture_task(task, config)
    if task.has_oracle:
        task = models.TaskSpec.from_dict(dict(
            task.to_dict(),
            oracle_command=[part.replace("{agents}", str(config.agents))
                            for part in task.oracle_command],
            p2p_command=[part.replace("{agents}", str(config.agents))
                         for part in task.p2p_command]))
        tree = (export_sace_ref(workspace)
                if workspace.track == models.TRACK_SACE and config.runner != "mock"
                else workspace.root)
        verdict = runners.grade_with_oracles(tree, task, task.files, timeout_s=config.timeout_s)
        workspace.extra["oracle_verdict"] = verdict
        return verdict.passed
    if config.runner == "mock":
        return fixture_intact(workspace.root, task)
    grader = TASKS[task.task_id][1] if task.task_id in TASKS else None
    if workspace.track == models.TRACK_SACE and workspace.extra.get("live"):
        cmd = check_command_for(task, config)
        if not cmd:
            return False
        result = sace_client(workspace).tool("run_tests", {
            "ref": workspace.extra["ref"], "command": cmd[0], "args": cmd[1:],
            "timeout_ms": 300000})
        return bool(result.get("passed"))
    tree = workspace.root if workspace.track == models.TRACK_WORKTREE else export_sace_ref(workspace)
    if grader is not None:
        return bool(grader(tree, config))
    return runners.run_check(check_command_for(task, config), tree,
                             config.timeout_s or task.timeout_s)


def teardown_track(workspace: models.TrackWorkspace, config: models.EvalConfig) -> None:
    """Stop the workspace's server and delete its work dir (the CLI skips this with --keep)."""
    stop_server(workspace)
    shutil.rmtree(workspace.extra.get("work_dir") or workspace.root, ignore_errors=True)
