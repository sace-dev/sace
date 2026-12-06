"""Single-agent, caller discovery, merge safety, and scoped-test scenarios."""

from __future__ import annotations

import math
import re
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from ..models import ClientKind, PillarMetrics, RepoKind, TrackKind
import difflib
from ..holdouts import analyze_diff, count_lint_findings, holdout_for, holdout_metrics
from ..models import PillarId

def caller_scores(found, expected):
    """Score exact identities. Duplicate answers earn no additional credit."""
    found, expected = set(found), set(expected)
    if not found and not expected:
        return 1.0, 1.0, 1.0
    matches = len(found & expected)
    precision = matches / len(found) if found else 0.0
    recall = matches / len(expected) if expected else 0.0
    f1 = 2 * precision * recall / (precision + recall) if matches else 0.0
    return precision, recall, f1

def is_mock(ctx):
    return ctx.runner.kind == ClientKind.MOCK

def project_checks(repo):
    if repo == RepoKind.AXUM:
        return (("cargo", "check", "--offline", "-p", "axum"),
                ("cargo", "test", "--offline", "-p", "axum"))
    # Project-local tsc, never hono's pinned pre-release tsgo (see repos.HONO_SACE_CONFIG).
    return (("./node_modules/.bin/tsc", "--noEmit"),
            ("./node_modules/.bin/vitest", "run"))

def coding_task(repo):
    if repo == RepoKind.AXUM:
        return (
            "Add a public HeaderMapExt::get_str method to axum-extra's header-map "
            "extension surface (create a new additive extension trait if necessary). "
            "It should return Option<&str> for the first value, returning None for "
            "a missing header or a non-visible-ASCII value. Export the trait from the "
            "crate root as axum_extra::HeaderMapExt so callers can write "
            "headers.get_str(\"x-name\"). Add tests for these "
            "cases and document the distinction from UTF-8 decoding. "
            "Compile and run cargo test --offline -p axum-extra."
        )
    return (
        "Add a headerValues(name) accessor to HonoRequest for incoming header values. "
        ""
        "Return one string containing the Fetch Headers combined value, or an "
        "empty array if absent. Preserve commas inside a value and Fetch's "
        "case-insensitive lookup. Add focused tests and JSDoc."
    )

def run_agent(ctx, prompt):
    if ctx.workspace is None:
        raise ValueError("live scenarios require an isolated upstream workspace")
    return ctx.runner.run(prompt, ctx.agent_cwd or ctx.workspace, env=ctx.env, sgp=ctx.sgp)

def numeric(data, field, *, count=False):
    value = data[field]
    allowed = type(value) is int if count else type(value) in (int, float)
    if not allowed or not math.isfinite(value) or value < 0:
        raise ValueError(f"invalid benchmark observation for {field}: {value!r}")
    return value

def ids(data, field):
    value = data[field]
    if not isinstance(value, list) or not all(isinstance(item, str) for item in value):
        raise ValueError(f"expected a list of strings for {field}")
    return frozenset(value)



MOCK_P1_PATCH = (
    "diff --git a/src/header_map_ext.rs b/src/header_map_ext.rs\n"
    "index 0000000..1111111 100644\n"
    "--- a/src/header_map_ext.rs\n"
    "+++ b/src/header_map_ext.rs\n"
    "@@ -1,2 +1,8 @@\n"
    " pub trait HeaderMapExt {\n"
    "-    fn placeholder(&self);\n"
    "+    /// First value as visible ASCII.\n"
    "+    fn get_str(&self, name: &str) -> Option<&str>;\n"
    " }\n"
    "+#[test]\n"
    "+fn get_str_missing() {}\n"
    "+// built in {tmp}\n"
)



def write_patch(ctx, diff_text):
    """Keep the landed diff for the blind A/B review, when the CLI asked for artifacts."""
    directory = getattr(ctx, "artifact_dir", None)
    if directory is not None:
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "agent.patch").write_text(diff_text, encoding="utf-8")



def review_task(pillar, repo, agents=1):
    """The task text a blind judge reads for one coding pillar, or None for non-coding pillars."""
    if pillar == PillarId.P1:
        return coding_task(repo)
    rust = repo == RepoKind.AXUM
    if pillar == PillarId.P3:
        from .swarm_pillars import EPIC_RULES, feature_assignment

        features = "; ".join(f"{feature}: {rule}" for feature, rule, _ in
                             feature_assignment(min(max(agents, 1), len(EPIC_RULES))))
        return ("Implement a frozen request-diagnostics epic in parallel, one feature per worker, "
                "each with focused tests, integrated onto one green branch without regressing "
                f"existing routing behavior. Features: {features}.")
    api = "api::status" if rust else "status in api.ts"
    if pillar == PillarId.P4:
        return (f"Change the shared {api} to take the status value as a parameter and update its "
                "existing caller in the same change. A concurrently queued compatible caller must be "
                "rebased, rejected by the semantic check, repaired, and landed without ever breaking "
                "the green branch.")
    if pillar == PillarId.P6:
        return (f"Wave one publishes {api}; wave two adds a consumer and wave three tests it. "
                "Wave 1.5 then changes the shared API to take a parameter. Restack waves two and "
                "three onto the refactor, repair the stale consumer, and keep every check green.")
    if pillar == PillarId.P9:
        return ("Three parallel lanes each add a route module with a shared status helper, an unused "
                "status helper, and a serve_route consumer. Consolidate the duplicated "
                "get_shared_route_status helper and the dead get_unused_route_status export while "
                "keeping every lane's serve_route behavior and tests intact.")
    if pillar == PillarId.P12:
        from .db_pillars import speculative_fixture

        path, *_, command = speculative_fixture(repo)
        return (f"Fix the root path normalization bug in {path}. The immutable regression test in "
                "the same file must pass; preserve it byte-for-byte. Modify only the path "
                f"normalization function. Run {' '.join(command)}.")
    return None





def mock_patch(ctx):
    """A small, track-neutral synthetic patch with one duplicated helper and one dead export."""
    feature = f"{ctx.pillar.value.lower()}_feature"
    tmp = f"/tmp/bench-{ctx.repo.value}-{ctx.pillar.value}-{ctx.track.value}0a1b2c"
    if ctx.repo == RepoKind.AXUM:
        path, lines = f"axum/src/bench_{feature}.rs", [
            f"pub fn {feature}(value: u16) -> u16 {{ normalize(value) }}",
            "fn normalize(value: u16) -> u16 { value.min(599) }",
            "fn normalize_copy(value: u16) -> u16 { value.min(599) }",
            f"pub fn {feature}_unused() -> u16 {{ 418 }}",
            "#[test]",
            f"fn {feature}_works() {{ assert_eq!({feature}(204), 204); }}",
            f"// built in {tmp}",
        ]
    else:
        path, lines = f"src/bench-{feature.replace('_', '-')}.ts", [
            f"export function {feature}(value: number): number {{ return normalize(value) }}",
            "function normalize(value: number): number { return Math.min(value, 599) }",
            "const normalizeCopy = (value: number): number => Math.min(value, 599)",
            f"export const {feature}Unused = (): number => 418",
            f"it('{feature} works', () => expect({feature}(204)).toBe(204))",
            f"// built in {tmp}",
        ]
    header = (f"diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n"
              f"@@ -0,0 +1,{len(lines)} @@\n")
    return header + "".join(f"+{line}\n" for line in lines)





def mock_quality(ctx, patch=None):
    """Synthetic quality metrics for --runner mock, with the patch kept for blind review."""
    holdout = holdout_for(ctx.pillar, ctx.repo)
    patch = mock_patch(ctx) if patch is None else patch
    write_patch(ctx, patch)
    return {
        "holdout_passed": True if holdout else None,
        "holdout_tests_passed": holdout.total if holdout else None,
        "holdout_tests_total": holdout.total if holdout else None,
        "lint_warnings": 0,
        **analyze_diff(patch, holdout.public_api if holdout else ()),
    }





def quality_baseline(ctx):
    """The landed-result baseline: the trial ref's commit on SACE, HEAD on worktree tracks."""
    if ctx.sgp is not None:
        return sace_call(ctx.sgp, "head", {"ref": ctx.sgp.ref})["commit_id"]
    from .db_pillars import git_trial

    return git_trial(ctx.workspace, ctx.env, "rev-parse", "HEAD")





def capture_quality(ctx, base, result, seeded=None):
    """Diff hygiene, strict lint, and the hidden holdout for any coding pillar's landed result.

    seeded maps repo-relative paths to the contents a SACE-only fixture had at base,
    so the SACE diff matches the worktree diff from the same seeded commit.
    """
    holdout = holdout_for(ctx.pillar, ctx.repo)
    try:
        if ctx.sgp is not None:
            sace_quality(ctx, base, holdout, result, seeded)
        else:
            worktree_quality(ctx, base, holdout, result)
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        result.notes.append(f"Quality capture failed: {exc}")
    return result





def p1_checks(repo):
    """The exact post-verification commands every P1 track must pass."""
    checks = project_checks(repo)
    if repo == RepoKind.AXUM:
        checks = tuple(tuple("axum-extra" if arg == "axum" else arg for arg in cmd)
                       for cmd in checks)
    return checks

def p1_efficiency(ctx):
    checks = p1_checks(ctx.repo)
    holdout = holdout_for(PillarId.P1, ctx.repo)
    if is_mock(ctx):
        patch = MOCK_P1_PATCH.replace("{tmp}", f"/tmp/bench-{ctx.repo.value}-P1-{ctx.track.value}0a1b2c")
        write_patch(ctx, patch)
        return PillarMetrics(
            pass_rate=1.0, total_agents=1, landed_agents=1, wall_s=9.0,
            setup_wall_s=0.5, agent_wall_s=7.0, integration_wall_s=0.5, verify_wall_s=1.0,
            total_tokens=2100, tool_search_calls=2, tool_search_wall_s=0.25,
            first_try_valid_call_rate=0.90, holdout_passed=True,
            holdout_tests_passed=holdout.total if holdout else None,
            holdout_tests_total=holdout.total if holdout else None, lint_warnings=0,
            **analyze_diff(patch, holdout.public_api if holdout else ()),
        )

    work = coding_task(ctx.repo)
    commands = " && ".join(" ".join(command) for command in checks)
    if ctx.track in (TrackKind.WORKTREE, TrackKind.WORKTREE_SHARED_TARGET):
        from ..runners import run_worktree
        from .db_pillars import git_trial

        base = git_trial(ctx.workspace, ctx.env, "rev-parse", "HEAD")
        # Both tracks verify the landed result with the identical checks list.
        result = run_worktree(
            ctx, [f"{work}\nRun {commands} before committing."], checks
        )
        if result.pass_rate == 0.0 or not result.landed_agents:
            result.landed_agents = 0
            result.pass_rate = 0.0
        worktree_quality(ctx, base, holdout, result)
        return result

    if ctx.sgp is None:
        raise ValueError("P1 requires a live SACE endpoint for this track")
    from ..runners import HostSampler

    sampler = HostSampler(worktree_paths=sace_trial_paths(ctx))
    started = time.monotonic()
    with sampler:
        baseline = sace_call(ctx.sgp, "head", {"ref": ctx.sgp.ref})
        prompt = (f"{work}\nRun both checks ({commands}) and commit your edit and tests to "
                  f"{ctx.sgp.ref} after both pass.")
        if not ctx.runner.zero_instructions:
            prompt += " Use sgp test with delta projection."
        setup_wall = time.monotonic() - started
        agent_started = time.monotonic()
        response = run_agent(ctx, prompt)
        agent_wall = time.monotonic() - agent_started
        # Integration: export the landed ref back to a Git tree, the counterpart of the
        # worktree track's merge.
        integration_wall = sace_integration_s(ctx, baseline.get("commit_id"))
        verify_started = time.monotonic()
        params = {"ref": ctx.sgp.ref, "projection": "delta"}
        test_passed = response.ok and sace_call(ctx.sgp, "head", {"ref": ctx.sgp.ref}) != baseline
        if test_passed:
            for command, *args in checks:
                test_passed &= sace_call(ctx.sgp,
                    "run_tests", {**params, "command": command, "args": args}
                )["passed"]
        verify_wall = time.monotonic() - verify_started
    wall = time.monotonic() - started
    sampler.record_retained()
    result = response.metrics
    result.total_agents = 1
    result.landed_agents = int(test_passed)
    result.pass_rate = float(test_passed)
    # wall_s is total start-to-finish time, matching the worktree runner.
    result.wall_s, result.setup_wall_s, result.agent_wall_s = wall, setup_wall, agent_wall
    result.integration_wall_s, result.verify_wall_s = integration_wall, verify_wall
    for name, value in sampler.summary().items():
        setattr(result, name, value)
    if isinstance(baseline, dict) and isinstance(baseline.get("commit_id"), str):
        sace_quality(ctx, baseline["commit_id"], holdout, result)
    return result





def sace_trial_paths(ctx):
    """Storage the SACE track is measured on: the fixture checkout plus the server data dir."""
    data_dir = getattr(ctx.sgp, "data_dir", None)
    return [path for path in (ctx.workspace, data_dir) if isinstance(path, (str, Path))]





def sace_integration_s(ctx, baseline_commit):
    """Time the surgical export_git that turns the landed SACE ref into a Git tree."""
    if not isinstance(baseline_commit, str) or ctx.workspace is None:
        return None
    with tempfile.TemporaryDirectory(prefix="integration-", dir=ctx.workspace.parent) as directory:
        started = time.monotonic()
        sace_call(ctx.sgp, "export_git", {
            "ref": ctx.sgp.ref, "out_dir": directory, "surgical": True,
            "base_ref": baseline_commit, "base_dir": str(ctx.workspace),
        })
        return time.monotonic() - started



def _apply(result, values):
    for name, value in values.items():
        setattr(result, name, value)



def worktree_quality(ctx, base, holdout, result):
    """Diff shape, strict lint, then the hidden holdout on the landed checkout."""
    from ..runners import run_process

    work = ctx.workspace
    diff = run_process(["git", "diff", base, "HEAD"], work, 120, ctx.env)
    if diff.exit_code == 0:
        write_patch(ctx, diff.stdout + "\n")
        _apply(result, analyze_diff(diff.stdout, holdout.public_api if holdout else ()))
    if holdout is None:
        return
    lint = run_process(holdout.lint, work, 900, ctx.env)
    result.lint_warnings = count_lint_findings(lint.stdout + "\n" + lint.stderr)
    path = work / holdout.path
    previous = path.read_bytes() if path.is_file() else None
    path.parent.mkdir(parents=True, exist_ok=True)
    current = previous.decode("utf-8", errors="replace") if previous is not None else None
    path.write_text(holdout.materialize(current), encoding="utf-8")
    try:
        run = run_process(holdout.command, work, 900, ctx.env)
    finally:
        if previous is None:
            path.unlink(missing_ok=True)
        else:
            path.write_bytes(previous)
    _apply(result, holdout_metrics(holdout, run.exit_code, run.stdout + "\n" + run.stderr))



def exported_diff(workspace, export_dir, seeded=None):
    """Unified diff of a surgical export against the base checkout.

    seeded overrides the base contents of paths that exist only in SACE.
    """
    seeded = seeded or {}
    chunks = []
    for file in sorted(export_dir.rglob("*")):
        if not file.is_file():
            continue
        name = file.relative_to(export_dir).as_posix()
        source = workspace / name
        existed = name in seeded or source.is_file()
        if name in seeded:
            before = seeded[name]
        else:
            before = source.read_text(encoding="utf-8", errors="replace") if existed else ""
        after = file.read_text(encoding="utf-8", errors="replace")
        if before == after:
            continue
        chunks.append(f"diff --git a/{name} b/{name}\n")
        chunks.extend(difflib.unified_diff(
            before.splitlines(keepends=True), after.splitlines(keepends=True),
            f"a/{name}" if existed else "/dev/null", f"b/{name}",
        ))
    return "".join(chunks)



def sace_quality(ctx, baseline_commit, holdout, result, seeded=None):
    """The SACE-track mirror of worktree_quality, evaluated against the trial ref."""
    endpoint = ctx.sgp
    seeded = seeded or {}
    current = None
    with tempfile.TemporaryDirectory(prefix="quality-", dir=ctx.workspace.parent) as directory:
        sace_call(endpoint, "export_git", {
            "ref": endpoint.ref, "out_dir": directory, "surgical": True,
            "base_ref": baseline_commit, "base_dir": str(ctx.workspace),
        })
        diff = exported_diff(ctx.workspace, Path(directory), seeded)
        if holdout is not None and holdout.append:
            landed, base_file = Path(directory) / holdout.path, ctx.workspace / holdout.path
            if landed.is_file():
                current = landed.read_text(encoding="utf-8", errors="replace")
            elif holdout.path in seeded:
                current = seeded[holdout.path]
            elif base_file.is_file():
                current = base_file.read_text(encoding="utf-8", errors="replace")
    write_patch(ctx, diff)
    _apply(result, analyze_diff(diff, holdout.public_api if holdout else ()))
    if holdout is None:
        return

    def run(command, **scope):
        binary, *args = command
        return sace_call(endpoint, "run_tests", {
            **scope, "command": binary, "args": args, "projection": "delta",
            "max_output_bytes": 262144, "timeout_ms": 900000,
        })

    lint = run(holdout.lint, ref=endpoint.ref)
    result.lint_warnings = count_lint_findings(lint.get("stdout", "") + "\n" + lint.get("stderr", ""))
    tx = sace_call(endpoint, "begin_tx", {"ref": endpoint.ref})["tx_id"]
    try:
        sace_call(endpoint, "write_file", {"tx_id": tx, "path": holdout.path,
                                           "content": holdout.materialize(current), "overwrite": True})
        outcome = run(holdout.command, tx_id=tx)
    finally:
        sace_call(endpoint, "abort", {"tx_id": tx})
    exit_code = outcome.get("exit_code", 0 if outcome.get("passed") else 1)
    _apply(result, holdout_metrics(
        holdout, exit_code, outcome.get("stdout", "") + "\n" + outcome.get("stderr", ""),
    ))

def caller_fixture(repo):
    """Return path/header/declarations and the compiler-unambiguous caller set."""
    if repo == RepoKind.AXUM:
        prefix = "axum/src/benchmark_caller_fixture/"
        target = "contract.rs::Policy::classify"
        files = {
            "lib.rs": ("pub mod contract;\npub mod exports;\n"
                       "pub mod api;\npub mod routing;\npub mod middleware;\n", ()),
            "contract.rs": ("", (
                "pub struct RequestPolicy;",
                "pub trait Policy { fn classify(&self) -> u16; }",
                "impl Policy for RequestPolicy { fn classify(&self) -> u16 { 204 } }",
                "pub struct Decoy;",
                "impl Decoy { pub fn classify(&self) -> u16 { 404 } }",
            )),
            "exports.rs": ("pub use crate::contract::{Policy, RequestPolicy};\n", ()),
            "api.rs": ("pub use crate::exports::{Policy, RequestPolicy};\n", ()),
            "routing.rs": ("use crate::api::{Policy, RequestPolicy};\n", (
                "pub fn status() -> u16 { RequestPolicy.classify() }",
                "pub fn record() -> u16 { Policy::classify(&RequestPolicy) }",
            )),
            "middleware.rs": ("use crate::api::{Policy, RequestPolicy};\n"
                              "use crate::contract::Decoy;\n", (
                "pub fn audit() -> u16 { RequestPolicy.classify() }",
                "pub fn decoy() -> u16 { Decoy.classify() }",
            )),
        }
    else:
        prefix = "src/benchmark-caller-fixture/"
        target = "contract.ts::classify"
        files = {
            "contract.ts": ("", (
                "export function classify(): number { return 204 }",
            )),
            "decoy.ts": ("", (
                "export function classify(): number { return 404 }",
            )),
            "exports.ts": ("export { classify } from './contract'\n", ()),
            "index.ts": ("export { classify as routeStatus } from './exports'\n", ()),
            "routing.ts": ("import { routeStatus } from './index'\n"
                           "import { classify as direct } from './contract'\n", (
                "export function status(): number { return routeStatus() }",
                "export function record(): number { return direct() }",
            )),
            "middleware.ts": ("import { classify } from './exports'\n"
                              "import { classify as decoyClassify } from './decoy'\n", (
                "export function audit(): number { return classify() }",
                "export function decoy(): number { return decoyClassify() }",
            )),
        }
    extension = "rs" if repo == RepoKind.AXUM else "ts"
    truth = {
        f"{prefix}routing.{extension}::{name}" for name in ("status", "record")
    } | {f"{prefix}middleware.{extension}::audit"}
    return prefix + target, {prefix + name: body for name, body in files.items()}, truth

def stage_caller_fixture(sgp, files):
    tx_id = sace_call(sgp, "begin_tx", {"ref": sgp.ref})["tx_id"]
    try:
        operations = []
        for path, (header, declarations) in files.items():
            operations.append({"op": "create_container", "path": path,
                               "external_imports": [header] if header else []})
            operations.extend(
                {"op": "create_symbol", "path": path, "body": body + "\n\n"}
                for body in declarations
            )
        sace_call(sgp, "stage_batch", {"tx_id": tx_id, "ops": operations})
        sace_call(sgp, "commit", {"tx_id": tx_id, "message": "Seed caller benchmark fixture"})
    except Exception:
        sace_call(sgp, "abort", {"tx_id": tx_id})
        raise

def p2_caller_discovery(ctx):
    target, files, truth = caller_fixture(ctx.repo)
    if is_mock(ctx):
        found = sorted(truth)[:2] + ["wrong/path::decoy"]
        result = PillarMetrics(total_tokens=1200, wall_s=3.5)
        contract_ok = True
    else:
        def ask():
            prompt = (
                f"Find every direct call to {target} in the seeded fixture. "
                "Include trait-dispatch calls to its implementation or calls "
                "through alias re-exports as applicable. Exclude import/export "
                "statements, declarations, and unrelated same-name calls. "
                "Return a JSON object with callers (array of repository-relative "
                "path::fully_qualified_enclosing_symbol) and contract (string "
                "signature including return type)."
            )
            if ctx.sgp:
                prompt += f" Read only from the configured SACE ref {ctx.sgp.ref}."
            response = run_agent(ctx, prompt)
            if not response.ok:
                raise RuntimeError("caller discovery agent failed")
            data = response.observation()
            return response.metrics, ids(data, "callers"), contract_matches(ctx.repo, data.get("contract"))

        if ctx.sgp:
            stage_caller_fixture(ctx.sgp, files)
            result, found, contract_ok = ask()
        else:
            created = ctx.workspace / next(iter(files)).rsplit("/", 1)[0]
            created.mkdir()
            try:
                for path, (header, bodies) in files.items():
                    (ctx.workspace / path).write_text(
                        header + "\n\n".join(bodies) + "\n", encoding="utf-8"
                    )
                # Verify the oracle fixture compiles without adding it to the
                # upstream project API or contaminating the source checkout.
                if ctx.repo == RepoKind.AXUM:
                    with tempfile.TemporaryDirectory() as out:
                        subprocess.run(
                            ["rustc", "--crate-type", "lib", "--edition", "2021",
                             str(created / "lib.rs"), "--out-dir", out],
                            env=ctx.env, cwd=ctx.workspace, check=True,
                        )
                else:
                    subprocess.run(
                        # Explicit files make tsc ignore tsconfig.json.
                        ["./node_modules/.bin/tsc", "--noEmit", "--skipLibCheck",
                         "--target", "es2022", *files],
                        env=ctx.env, cwd=ctx.workspace, check=True,
                    )
                result, found, contract_ok = ask()
            finally:
                shutil.rmtree(created)

    result.precision, result.recall, result.f1 = caller_scores(found, truth)
    result.pass_rate = float(result.f1 == 1.0 and contract_ok)
    if not contract_ok:
        result.notes.append("The reported contract did not match the target signature.")
    return result

def p4_semantic_merge_safety(ctx):
    caveat = "Rebase-only merge queues prevent broken main."
    if is_mock(ctx):
        return PillarMetrics(
            detect_ms=18000 if ctx.track == TrackKind.WORKTREE else 12,
            green_fix_s=27, wasted_ci_build_s=18, wasted_agent_tokens=0,
            pass_rate=1.0, notes=[caveat], **mock_quality(ctx),
        )
    fixture = merge_fixture(ctx.repo)
    runner = merge_queue_sace if ctx.sgp else merge_queue_worktree
    base = quality_baseline(ctx)
    result = runner(ctx, *fixture)
    result.notes[:0] = [caveat, "Both tracks use identical, scripted edits and repairs."]
    return capture_quality(ctx, base, result)

def p5_impacted_tests(ctx):
    fixture = impact_fixture(ctx.repo)
    planted = {target for target, _ in fixture[2]}
    if is_mock(ctx):
        export_s = None
        scoped_s, full_suite_s = 2.5, 12.0
        scoped, full, notes = planted, planted, []
    else:
        measure = measure_impact_sace if ctx.sgp else measure_impact_worktree
        scoped_s, full_suite_s, scoped, full, notes, export_s = measure(ctx, *fixture)
    return PillarMetrics(
        scoped_s=scoped_s, full_suite_s=full_suite_s, export_s=export_s,
        regression_recall=len(scoped & planted) / len(planted),
        speedup=full_suite_s / scoped_s if scoped_s else None,
        pass_rate=float(full == planted and scoped >= planted), notes=notes,
    )
def sace_call(endpoint, tool, arguments):
    envelope = endpoint.call(tool, arguments)
    if not envelope.get("ok"):
        failure = envelope.get("error", envelope.get("result", envelope))
        raise RuntimeError(f"{tool}: {failure}")
    return envelope["result"]

def merge_fixture(repo):
    """One API, two callers, and a textually disjoint caller addition."""
    if repo == RepoKind.AXUM:
        root = "axum/tests/"
        header = '#[path = "benchmark_merge/api.rs"]\nmod api;\n\n'
        case = '#[test]\nfn {name}() {{ assert_eq!(api::status({argument}), 204); }}\n\n'
        checks = ("cargo", "test", "--offline", "-p", "axum")
        return {
            "api": (root + "benchmark_merge/api.rs", "",
                    "pub fn status() -> u16 { 204 }\n\n",
                    "pub fn status(value: u16) -> u16 { value }\n\n"),
            "existing": (root + "benchmark_merge_existing.rs", header,
                         case.format(name="existing", argument=""),
                         case.format(name="existing", argument="204")),
            "added": (root + "benchmark_merge_added.rs", header,
                      case.format(name="added", argument=""),
                      case.format(name="added", argument="204")),
        }, (*checks, "--test", "benchmark_merge_existing"), (
            *checks, "--test", "benchmark_merge_added",
        )

    root = "src/benchmark-merge/"
    header = "import { status } from './api'\n\n" + VITEST_GLOBALS
    case = "const {name} = it('{name}', () => expect(status({argument})).toBe(204))\n\n"
    return {
        "api": (root + "api.ts", "", "export function status(): number { return 204 }\n\n",
                "export function status(value: number): number { return value }\n\n"),
        "existing": (root + "existing.test.ts", header, case.format(name="existing", argument=""),
                     case.format(name="existing", argument="204")),
        "added": (root + "added.test.ts", header, case.format(name="added", argument=""),
                  case.format(name="added", argument="204")),
    }, ("./node_modules/.bin/vitest", "run", "--globals", root + "existing.test.ts"), (
        "./node_modules/.bin/vitest", "run", "--globals", root + "added.test.ts",
    )

def merge_queue_worktree(ctx, files, check_existing, check_added):
    from ..runners import run_process
    from .db_pillars import git_trial

    work = ctx.workspace

    def write(part, updated=False):
        relative, header, base, new = files[part]
        path = work / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(header + (new if updated else base), encoding="utf-8")
        git_trial(work, ctx.env, "add", relative)

    def check(command):
        result = run_process(command, work, env=ctx.env)
        if result.exit_code or result.timed_out:
            raise RuntimeError(f"merge control build failed: {result.stderr[-2000:]}")

    write("api")
    write("existing")
    git_trial(work, ctx.env, "commit", "-qm", "Seed API and first caller")
    git_trial(work, ctx.env, "switch", "-c", "benchmark-queue-green")
    git_trial(work, ctx.env, "switch", "-c", "benchmark-queue-entry")
    write("added")
    git_trial(work, ctx.env, "commit", "-qm", "Add a compatible caller")
    check(check_added)
    git_trial(work, ctx.env, "switch", "benchmark-queue-green")
    write("api", updated=True)
    write("existing", updated=True)
    git_trial(work, ctx.env, "commit", "-qm", "Change API and existing caller together")
    check(check_existing)
    green_tip = git_trial(work, ctx.env, "rev-parse", "HEAD")
    git_trial(work, ctx.env, "switch", "benchmark-queue-entry")
    start = time.monotonic()
    git_trial(work, ctx.env, "rebase", "benchmark-queue-green")
    rejected = run_process(check_added, work, env=ctx.env)
    detect = time.monotonic() - start
    if rejected.exit_code == 0 or rejected.timed_out:
        raise RuntimeError("rebased queue entry did not produce the planted failure")
    if git_trial(work, ctx.env, "rev-parse", "benchmark-queue-green") != green_tip:
        raise RuntimeError("the failed queue job changed the green ref")
    write("added", updated=True)
    git_trial(work, ctx.env, "commit", "-qm", "Repair and requeue rejected caller")
    check(check_added)
    check(check_existing)
    git_trial(work, ctx.env, "switch", "benchmark-queue-green")
    git_trial(work, ctx.env, "merge", "--ff-only", "benchmark-queue-entry")
    return PillarMetrics(
        detect_ms=detect * 1000, green_fix_s=time.monotonic() - start,
        wasted_ci_build_s=rejected.wall_s, wasted_agent_tokens=0, pass_rate=1.0,
    )

def merge_queue_sace(ctx, files, check_existing, check_added):
    from .db_pillars import tx_commit

    endpoint = ctx.sgp

    def create(part):
        path, header, body, _ = files[part]
        return [
            {"op": "create_container", "path": path,
             "external_imports": header.splitlines(keepends=True)},
            {"op": "create_symbol", "path": path, "body": body},
        ]

    def check(command, **scope):
        binary, *args = command
        result = sace_call(endpoint, "run_tests", {
            **scope, "projection": "delta", "command": binary, "args": args,
        })
        if not result["passed"]:
            raise RuntimeError(f"merge fixture failed: {result.get('stderr', '')[-2000:]}")

    seeded, _ = tx_commit(endpoint, create("api") + create("existing"), "Seed API and caller")
    known = {part: seeded["results"][index]["result"]["symbol_id"]
             for part, index in (("api", 1), ("existing", 3))}
    tx = sace_call(endpoint, "begin_tx", {"ref": endpoint.ref})["tx_id"]
    committed = False
    try:
        staged = sace_call(endpoint, "stage_batch", {"tx_id": tx, "ops": create("added")})
        added = staged["results"][-1]["result"]["symbol_id"]
        check(check_added, tx_id=tx)
        tx_commit(endpoint, [
            {"op": "write_symbol", "symbol_id": symbol, "body": files[part][-1]}
            for part, symbol in known.items()
        ], "Change API and existing caller together")
        check(check_existing, ref=endpoint.ref)
        start = time.monotonic()
        preview = sace_call(endpoint, "preview_tx", {"tx_id": tx})
        detect = time.monotonic() - start
        if preview["would_commit"] or not any(preview.get(key) for key in (
            "stale_contracts", "head_diagnostics", "diagnostics",
        )):
            return PillarMetrics(
                pass_rate=0.0, wasted_ci_build_s=0.0, wasted_agent_tokens=0,
                notes=["The transaction preview missed the planted semantic conflict."],
            )
        sace_call(endpoint, "rebase_tx", {"tx_id": tx})
        sace_call(endpoint, "stage_batch", {"tx_id": tx, "ops": [
            {"op": "write_symbol", "symbol_id": added, "body": files["added"][-1]},
        ]})
        check(check_added, tx_id=tx)
        check(check_existing, tx_id=tx)
        sace_call(endpoint, "commit", {"tx_id": tx, "message": "Repair staged caller"})
        committed = True
        return PillarMetrics(
            detect_ms=detect * 1000, green_fix_s=time.monotonic() - start,
            wasted_ci_build_s=0.0, wasted_agent_tokens=0, pass_rate=1.0,
        )
    finally:
        if not committed:
            sace_call(endpoint, "abort", {"tx_id": tx})

def impact_fixture(repo):
    """Three independent callee mutations behind an intermediate caller."""
    names = ("wrong_status", "middleware_forwarding", "alias_default")
    if repo == RepoKind.AXUM:
        root = "axum/tests/"
        api, api_header = root + "benchmark_impact/api.rs", ""
        bridge, bridge_header = root + "benchmark_impact/bridge.rs", "use crate::api;\n\n"
        tests = root + "benchmark_impact.rs"
        test_header = ('#[path = "benchmark_impact/api.rs"]\nmod api;\n'
                       '#[path = "benchmark_impact/bridge.rs"]\nmod bridge;\n\n')
        function = "pub fn {name}() -> u16 {{ {value} }}\n\n"
        forwarding = "pub fn relay_{name}() -> u16 {{ api::{name}() }}\n\n"
        regression = ("#[test]\nfn benchmark_{name}() {{ "
                      "assert_eq!(bridge::relay_{name}(), 204); }}\n\n")
        full = ("cargo", "test", "--offline", "-p", "axum")
        scoped = (*full, "--test", "benchmark_impact")
    else:
        root = "src/benchmark-impact/"
        api, api_header = root + "api.ts", ""
        bridge = root + "bridge.ts"
        bridge_header = f"import {{ {', '.join(names)} }} from './api'\n\n"
        tests = root + "impact.test.ts"
        relays = ", ".join(f"relay_{name}" for name in names)
        test_header = f"import {{ {relays} }} from './bridge'\n\n" + VITEST_GLOBALS
        function = "export function {name}(): number {{ return {value} }}\n\n"
        forwarding = "export function relay_{name}(): number {{ return {name}() }}\n\n"
        regression = ("it('benchmark_{name}', "
                      "() => expect(relay_{name}()).toBe(204))\n\n")
        full = ("./node_modules/.bin/vitest", "run", "--globals")
        scoped = (*full, tests)
    files = {
        api: (api_header, [function.format(name=name, value=204) for name in names]),
        bridge: (bridge_header, [forwarding.format(name=name) for name in names]),
        tests: (test_header, [regression.format(name=name) for name in names]),
    }
    mutations = [(f"benchmark_{name}", function.format(name=name, value=451))
                 for name in names]
    return files, api, mutations, full, scoped

def result_caught(result, target):
    if result["timed_out"] or result["exit_code"] not in (0, 1, 101):
        raise RuntimeError(f"impact test command failed: {result.get('stderr', '')[-2000:]}")
    output = result.get("stdout", "") + result.get("stderr", "")
    marker = any(target in line and ("FAILED" in line or "FAIL " in line or "×" in line)
                 for line in output.splitlines())
    if result["exit_code"] and not marker:
        raise RuntimeError(f"impact check failed before named regression {target} ran")
    return result["exit_code"] != 0

def measure_impact_worktree(ctx, files, api, mutations, full, scoped):
    from ..runners import run_process

    for name, (header, declarations) in files.items():
        path = ctx.workspace / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(header + "".join(declarations), encoding="utf-8")
    if run_process(scoped, ctx.workspace, env=ctx.env).exit_code:
        raise RuntimeError("impact fixture failed before any regression was planted")
    scoped_time = full_time = 0.0
    scoped_caught, full_caught = set(), set()
    baseline = files[api][1]
    path = ctx.workspace / api
    for index, (target, mutation) in enumerate(mutations):
        path.write_text("".join([*baseline[:index], mutation, *baseline[index + 1:]]),
                        encoding="utf-8")
        try:
            for command, caught in ((scoped, scoped_caught), (full, full_caught)):
                result = run_process(command, ctx.workspace, env=ctx.env)
                if caught is scoped_caught:
                    scoped_time += result.wall_s
                else:
                    full_time += result.wall_s
                if result_caught({"exit_code": result.exit_code, "timed_out": result.timed_out,
                                  "stdout": result.stdout, "stderr": result.stderr}, target):
                    caught.add(target)
        finally:
            path.write_text("".join(baseline), encoding="utf-8")
    return scoped_time, full_time, scoped_caught, full_caught, [
        "The worktree scoped baseline selects the exact fixture test file.",
    ], None

def measure_impact_sace(ctx, files, api, mutations, full, scoped):
    from .db_pillars import tx_commit

    endpoint = ctx.sgp
    operations = []
    for path, (header, bodies) in files.items():
        operations.append({"op": "create_container", "path": path,
                           "external_imports": header.splitlines(keepends=True)})
        for index, body in enumerate(bodies):
            operation = {"op": "create_symbol", "path": path, "body": body}
            if path.endswith("impact.test.ts"):
                operation["display_name"] = mutations[index][0]
            operations.append(operation)
    staged, _ = tx_commit(endpoint, operations, "Seed impacted-test fixture")
    ids_to_mutate = [op["result"]["symbol_id"] for op in staged["results"][1:4]]
    scoped_time = full_time = 0.0
    scoped_caught, full_caught = set(), set()
    fallback_reasons = []

    def run(command, **options):
        binary, *args = command
        # Use the driver name so impact filtering recognizes Vitest.
        return sace_call(endpoint, "run_tests", {
            "command": binary, "args": args, "projection": "delta",
            "max_output_bytes": 262144, "timeout_ms": 300000, **options,
        })

    if not run(scoped, ref=endpoint.ref)["passed"]:
        raise RuntimeError("impact fixture failed before any regression was planted")
    for symbol, (target, mutation) in zip(ids_to_mutate, mutations, strict=True):
        tx = sace_call(endpoint, "begin_tx", {"ref": endpoint.ref})["tx_id"]
        try:
            sace_call(endpoint, "stage_batch", {"tx_id": tx, "ops": [
                {"op": "write_symbol", "symbol_id": symbol, "body": mutation},
            ]})
            started = time.monotonic()
            plan = sace_call(endpoint, "find_impacted_tests", {"tx_id": tx})
            preview = sace_call(endpoint, "preview_tx", {"tx_id": tx})
            if not preview["would_commit"]:
                raise RuntimeError("an impact mutation failed static validation")
            result = run(full, tx_id=tx, impacted_only=True)
            scoped_time += time.monotonic() - started
            if plan["fallback_to_full"] or not result.get("impacted_tests"):
                fallback_reasons.append(plan.get("fallback_reason") or result.get("impact_note"))
            if result_caught(result, target):
                scoped_caught.add(target)
            started = time.monotonic()
            result = run(full, tx_id=tx)
            full_time += time.monotonic() - started
            if result_caught(result, target):
                full_caught.add(target)
        finally:
            sace_call(endpoint, "abort", {"tx_id": tx})
    notes = [f"Scoped selection fell back on {len(fallback_reasons)} of {len(mutations)} mutations."]
    notes.extend(str(reason) for reason in dict.fromkeys(fallback_reasons) if reason)
    export_s = None
    try:
        export, export_s = local_impact_export(ctx)
        if "affected_tests" in export:
            scoped_time += export_s
        else:
            notes.append("The export_pr reply did not contain an affected-tests manifest.")
    except (RuntimeError, subprocess.SubprocessError) as exc:
        notes.append(f"Local affected-tests export unavailable: {exc}")
    return scoped_time, full_time, scoped_caught, full_caught, notes, export_s

def contract_matches(repo, signature):
    if not isinstance(signature, str):
        return False
    pattern = (r"\bclassify\s*\(\s*&self\s*\)\s*->\s*u16\b" if repo == RepoKind.AXUM
               else r"\bclassify\s*\(\s*\)\s*:\s*number\b")
    return bool(re.search(pattern, signature))

VITEST_GLOBALS = (
    "declare function it(name: string, run: () => void): void\n"
    "declare function expect(value: unknown): { toBe(expected: unknown): void }\n\n"
)

def local_impact_export(ctx):
    """Exercise the PR exporter against a local bare remote, with pushing disabled."""
    from .db_pillars import git_trial

    with tempfile.TemporaryDirectory(prefix="impact-export-") as directory:
        remote = Path(directory) / "origin.git"
        work = ctx.workspace
        git_trial(work, ctx.env, "clone", "--bare", "--local", str(work), str(remote))
        base = git_trial(work, ctx.env, "rev-parse", "HEAD")
        git_trial(work, ctx.env, "--git-dir", str(remote), "update-ref", "refs/heads/main", base)
        git_trial(work, ctx.env, "remote", "add", "origin", str(remote))
        try:
            started = time.monotonic()
            export = sace_call(ctx.sgp, "export_pr", {
                "ref": ctx.sgp.ref, "dry_run": True, "push": False, "open_pr": False,
                "title": "Benchmark fixture export",
            })
            return export, time.monotonic() - started
        finally:
            git_trial(work, ctx.env, "remote", "remove", "origin")
