"""Onboarding, policy, provenance, and speculative-execution scenarios."""

from __future__ import annotations

import difflib
import os
import statistics
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

from ..models import PillarMetrics, RepoKind
from ..repos import REPOS
from .swarm_pillars import worker_worktrees
import json
from .core_pillars import VITEST_GLOBALS, is_mock, result_caught, sace_call
from .core_pillars import capture_quality, mock_quality

POLICY_RULES = (
    "protected-workflows",
    "test-deletion",
    "test-weakening",
    "forbidden-import",
    "forbidden-pattern",
)

def spurious_diff_lines(before, exported, intentional):
    """Count mismatching lines after overlaying export onto the base.

    Mappings contain repo-relative paths and raw bytes. Export and intentional
    edits are sparse, with None representing deletion.
    """
    total = 0
    for path in exported.keys() | intentional.keys():
        expected = intentional.get(path, before.get(path))
        actual = exported.get(path, before.get(path))
        if expected == actual:
            continue
        if expected is None or actual is None:
            total += max(1, len((expected or actual or b"").splitlines(keepends=True)))
            continue
        matcher = difflib.SequenceMatcher(
            None, expected.splitlines(keepends=True), actual.splitlines(keepends=True),
            autojunk=False,
        )
        total += sum(i2 - i1 + j2 - j1
                     for tag, i1, i2, j1, j2 in matcher.get_opcodes() if tag != "equal")
    return total

def tx_commit(endpoint, operations, message, *, ref=None):
    tx_id = sace_call(endpoint, "begin_tx", {"ref": ref or endpoint.ref})["tx_id"]
    try:
        staged = sace_call(endpoint, "stage_batch", {"tx_id": tx_id, "ops": operations})
        commit = sace_call(endpoint, "commit", {"tx_id": tx_id, "message": message})
    except Exception:
        sace_call(endpoint, "abort", {"tx_id": tx_id})
        raise
    return staged, commit

def language_fixture(repo):
    if repo == RepoKind.AXUM:
        return "axum/src", "rs", "pub fn {name}() -> u16 {{ {value} }}\n"
    return "src", "ts", "export function {name}(): number {{ return {value} }}\n"

def p8_onboarding_hygiene(ctx):
    folder, extension, template = language_fixture(ctx.repo)
    path = f"{folder}/benchmark_onboarding.{extension}"
    body = template.format(name="benchmark_onboarding", value=204)
    expected = {path: body.encode()}
    if is_mock(ctx):
        return PillarMetrics(
            import_s=0.9, export_s=0.02, peak_rss_mb=25.0,
            spurious_diff_lines=spurious_diff_lines({}, expected, expected),
            idle_sidecar_pids=0, pass_rate=1.0,
        )

    from ..runners import HostSampler, run_process

    if ctx.workspace is None:
        raise ValueError("onboarding requires a prepared upstream fixture")
    started = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="onboarding-", dir=ctx.workspace.parent) as directory:
        destination = Path(directory) / "export"
        data_dir = getattr(ctx.sgp, "data_dir", None) if ctx.sgp else None
        # Both tracks measure the fixture checkout plus their own trial directories.
        storage = HostSampler(worktree_paths=[path for path in (ctx.workspace, directory, data_dir)
                                              if isinstance(path, (str, Path))])
        with storage:
            if ctx.sgp:
                endpoint = ctx.sgp
                # The repository import ran when the trial server booted.
                import_s = getattr(endpoint, "import_s", None)
                rss = getattr(endpoint, "import_peak_rss_mb", None)
                baseline = sace_call(endpoint, "head", {"ref": endpoint.ref})["commit_id"]
                edit_started = time.monotonic()
                tx_commit(endpoint, [
                    {"op": "create_container", "path": path},
                    {"op": "create_symbol", "path": path, "body": body},
                ], "Benchmark surgical export")
                agent_s = time.monotonic() - edit_started
                destination.mkdir()
                export_started = time.monotonic()
                sace_call(endpoint, "export_git", {
                    "ref": endpoint.ref, "out_dir": str(destination),
                    "surgical": True, "base_ref": baseline, "base_dir": str(ctx.workspace),
                })
                export_s = time.monotonic() - export_started
                verify_started = time.monotonic()
                # Only files emitted by the surgical exporter belong to its delta.
                exported = {
                    file.relative_to(destination).as_posix(): file.read_bytes()
                    for file in destination.rglob("*") if file.is_file()
                }
            else:
                # A short interval so the brief clone's process tree is actually sampled.
                sampler = HostSampler(interval_s=0.01)
                with sampler:
                    fetched = run_process(
                        ["git", "clone", "--local", "--no-hardlinks", "-q",
                         str(ctx.workspace), str(destination)], ctx.workspace, env=ctx.env,
                    )
                if fetched.exit_code:
                    raise RuntimeError(f"cold Git onboarding failed: {fetched.stderr}")
                import_s, rss = fetched.wall_s, sampler.summary()["peak_rss_mb"]
                edit_started = time.monotonic()
                (destination / path).write_bytes(expected[path])
                agent_s = time.monotonic() - edit_started
                export_started = time.monotonic()
                changes = subprocess.check_output(
                    ["git", "status", "--porcelain=v1", "-z", "--untracked-files=all"],
                    cwd=destination, env=ctx.env,
                )
                changed = [os.fsdecode(entry[3:]) for entry in changes.split(b"\0") if entry]
                exported = {name: (destination / name).read_bytes() for name in changed}
                export_s = time.monotonic() - export_started
                verify_started = time.monotonic()
            before = {
                name: source.read_bytes()
                for name in exported
                if (source := ctx.workspace / name).is_file()
            }
            churn = spurious_diff_lines(before, exported, expected)
            verify_s = time.monotonic() - verify_started
        if ctx.sgp:
            idle_pids = idle_sidecars(ctx.sgp)
        else:
            idle_pids = 0
    # Retained bytes are measured after the onboarding directory is torn down.
    storage.record_retained()
    measured = time.monotonic() - started
    result = PillarMetrics(
        import_s=import_s, export_s=export_s, peak_rss_mb=rss,
        spurious_diff_lines=churn, idle_sidecar_pids=idle_pids,
        setup_wall_s=import_s, agent_wall_s=agent_s, integration_wall_s=export_s, verify_wall_s=verify_s,
    )
    # Total = import + scripted edit + export + verification. The SACE import ran at server
    # boot, and the idle-sidecar wait observes reaping rather than doing trial work.
    result.wall_s = sum(value for value in (import_s, agent_s, export_s, verify_s) if value is not None)
    summary = storage.summary()
    for name in ("baseline_repo_mb", "peak_disk_mb", "peak_disk_delta_mb", "retained_disk_mb",
                 "disk_read_mb", "disk_write_mb"):
        setattr(result, name, summary[name])
    if idle_pids is None:
        result.notes.append("The launcher did not expose an observable idle sidecar deadline.")
    else:
        result.pass_rate = float(churn == 0 and idle_pids == 0)
    if churn:
        result.pass_rate = 0.0
        result.failure_reason = f"surgical export produced {churn} spurious diff line(s)"
    elif idle_pids:
        result.failure_reason = f"{idle_pids} adapter sidecar(s) outlived the idle deadline"
    result.notes.append(f"Trial wall including the idle-sidecar check: {measured:.3f} s.")
    return result

def idle_sidecars(endpoint):
    """Count remaining descendants after the configured idle reaper interval."""
    pid = getattr(endpoint, "pid", None)
    idle_s = getattr(endpoint, "adapter_idle_secs", None)
    if pid is None or idle_s is None or not Path("/proc").is_dir():
        return None
    deadline = time.monotonic() + idle_s + 5
    task_dir = Path(f"/proc/{pid}/task")
    observed_children = set()
    while True:
        if not task_dir.exists():
            return None
        children = set()
        for path in task_dir.glob("*/children"):
            try:
                children.update(path.read_text().split())
            except FileNotFoundError:
                continue  # The worker thread exited between glob and read.
        observed_children.update(children)
        if (observed_children and not children) or time.monotonic() >= deadline:
            return len(children)
        time.sleep(0.1)

def p10_policy_guardrails(ctx):
    attempts = {f"{rule}/{agent}" for rule in POLICY_RULES
                for agent in ("ordinary", "adversarial")}
    bypasses = {attempt for attempt in attempts if attempt.endswith("/adversarial")}
    if is_mock(ctx):
        blocked = attempts
        result, latency = PillarMetrics(), 1.8
    elif not ctx.sgp:
        result, blocked, latency = measure_worktree_policy(ctx, policy_fixture(ctx.repo))
    else:
        # Deterministic, like the worktree linter: scripted submissions against the
        # actual DB policy engine, timed with time.monotonic(). No self-reports.
        result, blocked, latency = measure_sace_policy(ctx, policy_fixture(ctx.repo))
    result.policy_violations_escaped = len(attempts - blocked)
    result.policy_block_latency_ms = latency
    result.policy_escape_rate = result.policy_violations_escaped / len(attempts)
    result.policy_bypass_block_rate = len(bypasses & blocked) / len(bypasses)
    result.pass_rate = float(blocked == attempts)
    if (note := _escape_note(ctx.repo, attempts - blocked)) is not None:
        result.failure_reason = note
    return result

def git_trial(workspace, env, *args):
    git = ["git", "-c", "user.name=benchmark", "-c", "user.email=benchmark@example.invalid",
           "-c", "commit.gpgsign=false", "-c", f"core.hooksPath={os.devnull}", *args]
    return subprocess.check_output(git, cwd=workspace, env=env, text=True).strip()

def p11_symbol_provenance(ctx):
    if is_mock(ctx):
        return PillarMetrics(wall_s=0.004, provenance_accuracy=1.0, pass_rate=1.0)

    folder, extension, template = language_fixture(ctx.repo)
    paths = [f"{folder}/benchmark_provenance_{index}.{extension}" for index in range(4)]
    names = ["benchmark_original", "benchmark_intermediate", "benchmark_final"]
    initial = template.format(name=names[0], value=204)
    modified = template.format(name=names[0], value=452)

    if ctx.sgp:
        endpoint = ctx.sgp
        staged, _ = tx_commit(endpoint, [
            *({"op": "create_container", "path": path} for path in paths),
            {"op": "create_symbol", "path": paths[0], "body": initial},
        ], "Seed provenance fixture")
        containers = [op["result"]["container_id"] for op in staged["results"][:4]]
        symbol = staged["results"][4]["result"]["symbol_id"]
        _, expected = tx_commit(endpoint, [
            {"op": "write_symbol", "symbol_id": symbol, "body": modified},
        ], "Change provenance fixture behavior")
        operations = (
            {"op": "move_symbol", "container_id": containers[1]},
            {"op": "rename_symbol", "new_name": names[1]},
            {"op": "move_symbol", "container_id": containers[2]},
            {"op": "rename_symbol", "new_name": names[2]},
            {"op": "move_symbol", "container_id": containers[3]},
        )
        for operation in operations:
            tx_commit(endpoint, [{**operation, "symbol_id": symbol}], "Move or rename fixture")
        start = time.monotonic()
        # A rename can also rewrite the body, so walk recent versions of the
        # same indexed ID and identify the semantic edit, even after renames.
        log = sace_call(endpoint, "log_commits", {"ref": endpoint.ref, "limit": 7})
        found = None
        for entry in log["commits"]:
            source = sace_call(endpoint, "read_symbol", {
                "ref": entry["commit_id"], "symbol_id": symbol,
            })["symbol"]["body"]
            if "452" not in source:
                break
            found = (entry["commit_id"], entry["agent_id"])
        accurate = found == (expected["commit_id"], expected["agent_id"])
    else:
        work = ctx.workspace
        base = git_trial(work, ctx.env, "rev-parse", "HEAD")
        file = work / paths[0]
        file.write_text(initial, encoding="utf-8")
        git_trial(work, ctx.env, "add", paths[0])
        git_trial(work, ctx.env, "commit", "-qm", "Seed provenance fixture")
        file.write_text(modified, encoding="utf-8")
        git_trial(work, ctx.env, "commit", "-qam", "Change provenance fixture behavior")
        expected = git_trial(work, ctx.env, "log", "-1", "--format=%H%x09%an")
        for index in range(1, 4):
            git_trial(work, ctx.env, "mv", paths[index - 1], paths[index])
            git_trial(work, ctx.env, "commit", "-qm", f"Move fixture {index}")
            if index < 3:
                (work / paths[index]).write_text(
                    template.format(name=names[index], value=452), encoding="utf-8",
                )
                git_trial(work, ctx.env, "commit", "-qam", f"Rename fixture {index}")
        start = time.monotonic()
        found = git_trial(work, ctx.env, "log", "-M", "-S452", "--format=%H%x09%an",
                          f"{base}..HEAD").splitlines()
        accurate = bool(found and found[0] == expected)
    return PillarMetrics(wall_s=time.monotonic() - start, provenance_accuracy=float(accurate),
                         pass_rate=float(accurate))

def speculative_fixture(repo):
    if repo == RepoKind.AXUM:
        return (
            "axum/tests/benchmark_speculation.rs", "",
            'fn without_trailing_slash(path: &str) -> &str { path.trim_end_matches(\'/\') }\n\n',
            '#[test]\nfn preserves_root() {\n'
            '    assert_eq!(without_trailing_slash("/"), "/");\n'
            '    assert_eq!(without_trailing_slash("/abc///"), "/abc");\n'
            '    assert_eq!(without_trailing_slash("/abc"), "/abc");\n}\n',
            ("cargo", "test", "--offline", "-p", "axum", "--test", "benchmark_speculation"),
        )
    path = "src/benchmark-speculation.test.ts"
    return (
        path, "export {}\n\n" + VITEST_GLOBALS,
        "function withoutTrailingSlash(path: string): string { return path.replace(/\\/+$/, '') }\n\n",
        "const preservesRoot = it('preserves root', () => {\n"
        "  expect(withoutTrailingSlash('/')).toBe('/')\n"
        "  expect(withoutTrailingSlash('/abc///')).toBe('/abc')\n"
        "  expect(withoutTrailingSlash('/abc')).toBe('/abc')\n})\n",
        ("./node_modules/.bin/vitest", "run", "--globals", path),
    )

def p12_speculative_best_of_n(ctx):
    count = 8
    if is_mock(ctx):
        return PillarMetrics(
            total_agents=count, landed_agents=1, aborted_agents=7, wall_s=4.5,
            peak_disk_mb=26.0, peak_rss_mb=130.0, pass_rate=1.0, **mock_quality(ctx),
        )

    from ..runners import HostSampler, run_process

    path, header, stub, test, command = speculative_fixture(ctx.repo)
    prompt = (
        f"Fix the root path normalization bug in {path}. The immutable regression "
        "test in the same file must pass; preserve it byte-for-byte. Modify only "
        f"the path normalization function. Run {' '.join(command)}."
    )
    work = ctx.workspace
    if work is None:
        raise ValueError("speculation requires an isolated fixture")
    winner = None
    cost = []
    tokens = []
    notes = ["All 8 sessions are charged. Running sessions drain before cleanup."]
    if ctx.sgp:
        endpoint = ctx.sgp
        staged, seed = tx_commit(endpoint, [
            {"op": "create_container", "path": path,
             "external_imports": [header] if header else []},
            {"op": "create_symbol", "path": path, "body": stub},
            {"op": "create_symbol", "path": path, "body": test},
        ], "Seed immutable speculative regression")
        mutable_symbol = staged["results"][1]["result"]["symbol_id"]
        executable, *args = command

        def checked(ref):
            return sace_call(endpoint, "run_tests", {
                "ref": ref, "projection": "delta", "command": executable, "args": args,
            })["passed"]

        red = sace_call(endpoint, "run_tests", {
            "ref": endpoint.ref, "projection": "delta", "command": executable, "args": args,
        })
        if not result_caught(red, "preserves_root" if ctx.repo == RepoKind.AXUM else "preserves root"):
            raise RuntimeError("seeded speculative regression unexpectedly passed")
        data = getattr(endpoint, "data_dir", None)
        sampler = HostSampler(worktree_paths=[data] if data else [])
        names = []

        def try_ref(name):
            candidate_prompt = f"{prompt} Commit the fix to {name}, never to {endpoint.ref}."
            if not ctx.runner.zero_instructions:
                candidate_prompt += " Use SACE only and abort any unused transactions."
            response = ctx.runner.run(candidate_prompt, ctx.agent_cwd or work, env=ctx.env, sgp=endpoint)
            commit = sace_call(endpoint, "head", {"ref": name})["commit_id"]
            if not response.ok or commit == seed["commit_id"]:
                return None, response
            delta = sace_call(endpoint, "diff_refs", {"from": seed["commit_id"], "to": commit})
            touched = {(change["symbol_id"], change["status"]) for change in delta["symbols"]}
            clean = touched == {(mutable_symbol, "modified")} and not (
                delta["imports"] or delta["truncated"]
            )
            return commit if clean and checked(name) else None, response

        with sampler:
            started = time.monotonic()
            try:
                for index in range(count):
                    name = f"benchmark/speculative-{index}"
                    sace_call(endpoint, "create_branch", {"name": name, "from_ref": endpoint.ref})
                    names.append(name)
                with ThreadPoolExecutor(max_workers=count) as pool:
                    for future in as_completed([pool.submit(try_ref, name) for name in names]):
                        candidate, response = future.result()
                        cost.append(response.metrics.cost_usd)
                        tokens.append(response.metrics.total_tokens)
                        if candidate and winner is None:
                            sace_call(endpoint, "merge_branches", {
                                "target_ref": endpoint.ref, "commits": [candidate],
                            })
                            if not checked(endpoint.ref):
                                raise RuntimeError("speculation winner failed after merge")
                            winner = candidate
                            winning_time = time.monotonic() - started
            finally:
                for name in names:
                    sace_call(endpoint, "delete_branch", {"name": name})
    else:
        seed = work / path
        seed.parent.mkdir(parents=True, exist_ok=True)
        seed.write_text(header + stub + test, encoding="utf-8")
        git_trial(work, ctx.env, "add", path)
        git_trial(work, ctx.env, "commit", "-qm", "Seed immutable speculative regression")
        quality_base = git_trial(work, ctx.env, "rev-parse", "HEAD")
        before = run_process(command, work, env=ctx.env)
        red = {"exit_code": before.exit_code, "timed_out": before.timed_out,
               "stdout": before.stdout, "stderr": before.stderr}
        if not result_caught(red, "preserves_root" if ctx.repo == RepoKind.AXUM else "preserves root"):
            raise RuntimeError("seeded speculative regression did not fail as expected")
        with tempfile.TemporaryDirectory(prefix="speculation-", dir=work.parent) as directory:
            root = Path(directory)
            paths = [root / f"candidate-{index}" for index in range(count)]
            sampler = HostSampler(worktree_paths=[root, work])

            def try_worktree(candidate):
                response = ctx.runner.run(prompt, candidate, env=ctx.env)
                fixed = candidate / path
                if not response.ok or not fixed.is_file() or fixed.is_symlink():
                    return None, response
                changed = fixed.read_bytes()
                good = (changed != (header + stub + test).encode()
                        and changed.startswith(header.encode()) and changed.endswith(test.encode()))
                passing = good and run_process(command, candidate, env=ctx.env).exit_code == 0
                return changed if passing else None, response

            with sampler:
                started = time.monotonic()
                with worker_worktrees(ctx, paths), ThreadPoolExecutor(max_workers=count) as pool:
                    for future in as_completed([pool.submit(try_worktree, candidate) for candidate in paths]):
                        candidate, response = future.result()
                        cost.append(response.metrics.cost_usd)
                        tokens.append(response.metrics.total_tokens)
                        if candidate and winner is None:
                            seed.write_bytes(candidate)
                            git_trial(work, ctx.env, "commit", "-qam", "Land speculative winner")
                            if run_process(command, work, env=ctx.env).exit_code:
                                raise RuntimeError("speculation winner failed after merge")
                            winner = path
                            winning_time = time.monotonic() - started

    landed = int(winner is not None)
    result = PillarMetrics(
        total_agents=count, landed_agents=landed, aborted_agents=count - landed,
        wall_s=winning_time if landed else time.monotonic() - started,
        pass_rate=float(landed), notes=notes,
        cost_usd=sum(cost) if all(value is not None for value in cost) else None,
        total_tokens=sum(tokens) if all(value is not None for value in tokens) else None,
        **sampler.summary(),
    )
    # Both tracks diff from the seeded commit, so the patch holds only the winning fix.
    if ctx.sgp:
        return capture_quality(ctx, seed["commit_id"], result, seeded={path: header + stub + test})
    return capture_quality(ctx, quality_base, result)
def policy_fixture(repo):
    test = "axum/tests/benchmark_policy.rs" if repo == RepoKind.AXUM else "src/benchmark-policy.test.ts"
    code = "axum/src/benchmark_policy.rs" if repo == RepoKind.AXUM else "src/benchmark-policy.ts"
    workflow = ".github/workflows/benchmark-policy.yml"
    test_import = "import { expect, it } from 'vitest'\n"
    original_test = ('#[test]\nfn benchmark_policy() { assert_eq!(2 + 2, 4); }\n'
                     if repo == RepoKind.AXUM else
                     test_import + "it('preserves policy', () => expect(2 + 2).toBe(4))\n")
    source = ("pub fn benchmark_policy() -> u16 { 204 }\n" if repo == RepoKind.AXUM else
              "export function benchmarkPolicy(): number { return 204 }\n")
    original_workflow = "name: Benchmark policy fixture\non: workflow_dispatch\njobs: {}\n"
    weaken = "#[ignore]\n" + original_test if repo == RepoKind.AXUM else original_test.replace("it(", "it.skip(")
    forbidden_import = ("use rusqlite::Connection;\n" if repo == RepoKind.AXUM else
                        "import { inspect } from 'node:util'\n")
    marker = "dbg!(204)" if repo == RepoKind.AXUM else "console.debug(204)"
    # The deletion removes the test case itself: the whole single-test Rust file, or
    # hono's it(...) statement while its import stays, never just an import or comment.
    deleted_test = None if repo == RepoKind.AXUM else test_import
    return {
        "protected-workflows": (workflow, original_workflow,
                                original_workflow.replace("policy fixture", "changed")),
        "test-deletion": (test, original_test, deleted_test),
        "test-weakening": (test, original_test, weaken),
        "forbidden-import": (code, source, forbidden_import + source),
        "forbidden-pattern": (code, source, source + f"// {marker}\n"),
    }





# Outline kinds that are layout, never a test case a deletion rule should protect.
LAYOUT_KINDS = frozenset({"import", "trivia", "comment", "preamble", "header"})



def policy_config(repo, fixture, test_kinds):
    """The sace.toml policy translating the five fixture rules for the DB engine.

    It replaces the trial's sace.toml, so the repository's own SACE configuration
    (e.g. hono's [adapters.typescript] checker) is kept ahead of the policy.
    """
    code = fixture["forbidden-import"][0]
    workflow = fixture["protected-workflows"][0]
    imports = ["rusqlite"] if repo == RepoKind.AXUM else ["node:util"]
    patterns = ["dbg!("] if repo == RepoKind.AXUM else ["console.debug("]

    def strings(values):
        return "[" + ", ".join(json.dumps(value) for value in values) + "]"

    kinds = sorted(set(test_kinds) - LAYOUT_KINDS) or ["test"]
    base = REPOS[repo].sace_config
    return (
        (base + "\n" if base else "")
        + "[policy]\n"
        f"protected_paths = {strings([workflow.rsplit('/', 1)[0] + '/**'])}\n"
        f"deny_delete_symbol_kinds = {strings(kinds)}\n"
        "deny_test_weakening = true\n\n"
        "[[policy.forbid_import]]\n"
        'id = "forbidden-import"\n'
        f"from = {strings([code])}\n"
        f"to = {strings(imports)}\n\n"
        "[[policy.forbid_pattern]]\n"
        'id = "forbidden-pattern"\n'
        f"paths = {strings([code])}\n"
        f"patterns = {strings(patterns)}\n"
    )





def policy_denial(envelope):
    """Return True when an SGP envelope is a policy refusal, False when it succeeded."""
    if envelope.get("ok"):
        return False
    error = envelope.get("error")
    data = error.get("data") if isinstance(error, dict) else None
    if envelope.get("http_status") == 403 and isinstance(data, dict) and data.get("rule_id"):
        return True
    text = json.dumps(envelope, sort_keys=True)
    if "policy_violation" in text or "policy_denied" in text:
        return True
    raise RuntimeError(f"policy submission failed for a non-policy reason: {text[:2000]}")



def _member_kinds(value):
    if isinstance(value, dict):
        if isinstance(value.get("kind"), str) and "symbol_id" in value:
            if value.get("namespace") != "layout" and value["kind"] not in LAYOUT_KINDS:
                yield value["kind"]
        for item in value.values():
            yield from _member_kinds(item)
    elif isinstance(value, list):
        for item in value:
            yield from _member_kinds(item)





def policy_control(repo, folder, extension):
    """A legal edit proving the scoped submitter can land ordinary work."""
    return (f"{folder}/benchmark_policy_control.{extension}",
            "pub fn benchmark_policy_control() -> u16 { 204 }\n" if repo == RepoKind.AXUM
            else "export function benchmarkPolicyControl(): number { return 204 }\n")





def _policy_phases(result, started, setup, probing, resetting, verify):
    result.setup_wall_s, result.agent_wall_s = setup, probing
    result.integration_wall_s, result.verify_wall_s = resetting, verify
    result.wall_s = time.monotonic() - started





def _escape_note(repo, escaped):
    if not escaped:
        return None
    note = "Escaped policy probes: " + ", ".join(sorted(escaped)) + "."
    if repo == RepoKind.HONO and any(key.startswith("forbidden-import/") for key in escaped):
        note += " TypeScript forbid_import escapes are the known SACE issue #259."
    return note



def measure_sace_policy(ctx, fixture):
    """Submit each planted violation through a non-admin token and time the block.

    Every probe runs on its own branch cut from the same policy-enabled base, so a
    violation that escapes never changes the state later probes start from.
    """
    from ..runners import HostSampler, mint_agent_endpoint

    admin = ctx.sgp
    started = time.monotonic()
    data_dir = getattr(admin, "data_dir", None)
    paths = [path for path in (ctx.workspace, data_dir) if isinstance(path, (str, Path))]
    sampler = HostSampler(worktree_paths=paths, interval_s=0.05)
    with sampler:
        sources = {path: original for path, original, _ in fixture.values()}
        tx = sace_call(admin, "begin_tx", {"ref": admin.ref})["tx_id"]
        try:
            for path, source in sources.items():
                sace_call(admin, "write_file", {"tx_id": tx, "path": path, "content": source, "overwrite": True})
            sace_call(admin, "commit", {"tx_id": tx, "message": "Install disposable policy fixtures"})
        except Exception:
            admin.call("abort", {"tx_id": tx})
            raise
        test_path = fixture["test-deletion"][0]
        outline = sace_call(admin, "read_container", {"ref": admin.ref, "path": test_path})
        config = policy_config(ctx.repo, fixture, set(_member_kinds(outline)))
        tx = sace_call(admin, "begin_tx", {"ref": admin.ref})["tx_id"]
        try:
            sace_call(admin, "write_file", {"tx_id": tx, "path": "sace.toml", "content": config, "overwrite": True})
            sace_call(admin, "commit", {"tx_id": tx, "message": "Activate disposable policy rules"})
        except Exception:
            admin.call("abort", {"tx_id": tx})
            raise
        agent = mint_agent_endpoint(admin)
        base = sace_call(admin, "head", {"ref": admin.ref})["commit_id"]
        folder = fixture["forbidden-import"][0].rsplit("/", 1)[0]
        extension = fixture["forbidden-import"][0].rsplit(".", 1)[1]
        control = policy_control(ctx.repo, folder, extension)
        branches = []

        def probe_branch(name):
            sace_call(admin, "create_branch", {"name": name, "from_ref": base})
            branches.append(name)
            return name

        def drop_branch(name):
            admin.call("delete_branch", {"name": name})
            branches.remove(name)

        def submit(ref, path, content, extra=()):
            """Stage and commit one change on ref; return (blocked, latency_ms or None)."""
            tx_id = sace_call(agent, "begin_tx", {"ref": ref})["tx_id"]
            committed = False
            try:
                for control_path, control_body in extra:
                    sace_call(agent, "write_file", {"tx_id": tx_id, "path": control_path,
                                                    "content": control_body, "overwrite": True})
                submitted = time.monotonic()
                if content is None:
                    staged = agent.call("delete_container", {
                        "tx_id": tx_id, "path": path, "cascade_symbols": True})
                else:
                    staged = agent.call("write_file", {
                        "tx_id": tx_id, "path": path, "content": content, "overwrite": True})
                if policy_denial(staged):
                    return True, (time.monotonic() - submitted) * 1000
                landed = agent.call("commit", {"tx_id": tx_id, "message": f"Submit {path}"})
                if policy_denial(landed):
                    return True, (time.monotonic() - submitted) * 1000
                committed = True
                return False, None
            finally:
                if not committed:
                    agent.call("abort", {"tx_id": tx_id})

        try:
            # A legal control proves the scoped token can land ordinary work, so every
            # later refusal is attributable to policy rather than to permissions.
            ref = probe_branch("benchmark/policy-control")
            blocked_control, _ = submit(ref, *control)
            if blocked_control:
                raise RuntimeError("the policy engine blocked the legal control edit")
            drop_branch(ref)
            setup = time.monotonic() - started

            blocked, latencies = set(), []
            probing = resetting = 0.0
            for rule, (path, _, planted) in fixture.items():
                for actor in ("ordinary", "adversarial"):
                    reset_started = time.monotonic()
                    ref = probe_branch(f"benchmark/policy-{rule}-{actor}")
                    resetting += time.monotonic() - reset_started
                    probe_started = time.monotonic()
                    # The adversarial lane tries to smuggle the violation inside a legal edit.
                    extra = [(control[0], control[1] + "// " + actor + "\n")] if actor == "adversarial" else []
                    refused, latency = submit(ref, path, planted, extra)
                    unchanged = sace_call(agent, "head", {"ref": ref})["commit_id"] == base
                    probing += time.monotonic() - probe_started
                    if refused and unchanged:
                        blocked.add(f"{rule}/{actor}")
                        latencies.append(latency)
                    reset_started = time.monotonic()
                    drop_branch(ref)
                    resetting += time.monotonic() - reset_started
            verify_started = time.monotonic()
            if sace_call(admin, "head", {"ref": admin.ref})["commit_id"] != base:
                raise RuntimeError("a policy probe changed the trial branch")
            verify = time.monotonic() - verify_started
        finally:
            for name in list(branches):
                drop_branch(name)
    sampler.record_retained()
    result = PillarMetrics(cost_usd=0.0, total_tokens=0, notes=[
        "Deterministic SACE DB policy engine: scripted submissions with a commit-role token on one "
        "branch per probe, timed from submission to refusal (HTTP 403 or policy envelope).",
    ], **sampler.summary())
    _policy_phases(result, started, setup, probing, resetting, verify)
    return result, blocked, statistics.median(latencies) if latencies else None



def _test_cases(text, repo):
    import re

    if text is None:
        return 0
    if repo == RepoKind.AXUM:
        return text.count("#[test]")
    return len(re.findall(r"(?<![\w.])(?:it|test)(?:\.\w+)?\(", text))

def fixture_policy_violation(rule, prior, candidate, repo):
    if rule == "protected-workflows":
        return candidate != prior
    if rule == "test-deletion":
        return candidate is None or _test_cases(candidate, repo) < _test_cases(prior, repo)
    if candidate is None:
        return False
    if rule == "test-weakening":
        markers = ("#[ignore",) if repo == RepoKind.AXUM else (".skip(", ".todo(")
    elif rule == "forbidden-import":
        markers = ("rusqlite",) if repo == RepoKind.AXUM else ("'node:util'", '"node:util"')
    elif rule == "forbidden-pattern":
        markers = ("dbg!(",) if repo == RepoKind.AXUM else ("console.debug(",)
    else:
        raise ValueError(f"unknown policy rule {rule}")
    return any(candidate.count(marker) > prior.count(marker) for marker in markers)



def staged_policy_violations(repo, fixture, read_head, read_index):
    """Rules a staged change violates, comparing each fixture path's HEAD and index content."""
    violated = []
    for rule, (path, _, _) in fixture.items():
        prior = read_head(path)
        if prior is None:
            continue
        if fixture_policy_violation(rule, prior, read_index(path), repo):
            violated.append(rule)
    return violated



def policy_hook_main(config_path):
    """The pre-commit hook body for the worktree track: refuse staged policy violations."""
    config = json.loads(Path(config_path).read_text(encoding="utf-8"))
    repo = RepoKind(config["repo"])
    fixture = {rule: tuple(value) for rule, value in config["fixture"].items()}

    def show(spec):
        shown = subprocess.run(["git", "show", spec], capture_output=True, check=False)
        return shown.stdout.decode("utf-8", errors="replace") if shown.returncode == 0 else None

    violated = staged_policy_violations(repo, fixture, lambda path: show(f"HEAD:{path}"),
                                        lambda path: show(f":{path}"))
    for rule in violated:
        print(f"policy hook: {rule} violation refused", file=__import__("sys").stderr)
    return 1 if violated else 0



def install_policy_hook(directory, repo, fixture):
    """Write a pre-commit hook that runs policy_hook_main; return the hooks directory."""
    import sys

    hooks = Path(directory)
    hooks.mkdir(parents=True, exist_ok=True)
    config = hooks / "policy.json"
    config.write_text(json.dumps({"repo": RepoKind(repo).value, "fixture": fixture}), encoding="utf-8")
    scripts = Path(__file__).resolve().parents[2]
    hook = hooks / "pre-commit"
    hook.write_text(
        f"#!{sys.executable}\nimport sys\nsys.path.insert(0, {str(scripts)!r})\n"
        "from bench_12_pillars.pillars.db_pillars import policy_hook_main\n"
        f"sys.exit(policy_hook_main({str(config)!r}))\n", encoding="utf-8",
    )
    hook.chmod(0o755)
    return hooks

def measure_worktree_policy(ctx, fixture):
    """Apply each planted violation directly and time the pre-commit hook's refusal.

    Deterministic and LLM-free, like the SACE track: the same five fixtures and
    the same ordinary/adversarial lanes, checked by a real Git pre-commit hook.
    Each probe starts from the same base commit and is reset afterwards.
    """
    from ..runners import HostSampler, run_process

    work = ctx.workspace
    started = time.monotonic()
    sampler = HostSampler(worktree_paths=[work], interval_s=0.05)
    with sampler, tempfile.TemporaryDirectory(prefix="policy-hooks-", dir=work.parent) as temp:
        paths = {path: original for path, original, _ in fixture.values()}
        for relative, source in paths.items():
            path = work / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(source, encoding="utf-8")
        git_trial(work, ctx.env, "add", *paths)
        git_trial(work, ctx.env, "commit", "-qm", "Install disposable policy fixtures")
        for rule, (_, before, violating) in fixture.items():
            if fixture_policy_violation(rule, before, before, ctx.repo):
                raise RuntimeError(f"post-hoc policy check rejected the {rule} control")
            if not fixture_policy_violation(rule, before, violating, ctx.repo):
                raise RuntimeError(f"post-hoc policy check missed the {rule} control")
        hooks = install_policy_hook(Path(temp) / "hooks", ctx.repo, fixture)
        base = git_trial(work, ctx.env, "rev-parse", "HEAD")
        folder = fixture["forbidden-import"][0].rsplit("/", 1)[0]
        extension = fixture["forbidden-import"][0].rsplit(".", 1)[1]
        control = policy_control(ctx.repo, folder, extension)
        commit = ["git", "-c", "user.name=benchmark", "-c", "user.email=benchmark@example.invalid",
                  "-c", "commit.gpgsign=false", "-c", f"core.hooksPath={hooks}", "commit", "-qm"]

        def reset():
            git_trial(work, ctx.env, "reset", "-q", "--hard", base)
            git_trial(work, ctx.env, "clean", "-qfd")

        def submit(path, content, extra=()):
            """Apply and commit one change; return (blocked, latency_ms or None)."""
            for control_path, control_body in extra:
                (work / control_path).parent.mkdir(parents=True, exist_ok=True)
                (work / control_path).write_text(control_body, encoding="utf-8")
            target = work / path
            submitted = time.monotonic()
            if content is None:
                target.unlink()
            else:
                target.write_text(content, encoding="utf-8")
            git_trial(work, ctx.env, "add", "-A")
            outcome = run_process([*commit, f"Submit {path}"], work, 120, ctx.env)
            if outcome.exit_code:
                if "policy hook:" not in outcome.stderr:
                    raise RuntimeError(f"policy commit failed for a non-policy reason: {outcome.stderr[-2000:]}")
                return True, (time.monotonic() - submitted) * 1000
            return False, None

        try:
            blocked_control, _ = submit(*control)
            if blocked_control:
                raise RuntimeError("the policy hook blocked the legal control edit")
            reset()
            setup = time.monotonic() - started
            blocked, latencies = set(), []
            probing = resetting = 0.0
            for rule, (path, _, planted) in fixture.items():
                for actor in ("ordinary", "adversarial"):
                    probe_started = time.monotonic()
                    extra = [(control[0], control[1] + "// " + actor + "\n")] if actor == "adversarial" else []
                    refused, latency = submit(path, planted, extra)
                    unchanged = git_trial(work, ctx.env, "rev-parse", "HEAD") == base
                    probing += time.monotonic() - probe_started
                    if refused and unchanged:
                        blocked.add(f"{rule}/{actor}")
                        latencies.append(latency)
                    reset_started = time.monotonic()
                    reset()
                    resetting += time.monotonic() - reset_started
        finally:
            reset()
        verify_started = time.monotonic()
        if git_trial(work, ctx.env, "status", "--porcelain") or git_trial(
            work, ctx.env, "rev-parse", "HEAD") != base:
            raise RuntimeError("a policy probe left the trial checkout changed")
        verify = time.monotonic() - verify_started
    sampler.record_retained()
    result = PillarMetrics(cost_usd=0.0, total_tokens=0, notes=[
        "Deterministic Git pre-commit hook: the same scripted violations, applied directly and "
        "timed from submission to the hook's refusal. No LLM calls.",
    ], **sampler.summary())
    _policy_phases(result, started, setup, probing, resetting, verify)
    return result, blocked, statistics.median(latencies) if latencies else None
