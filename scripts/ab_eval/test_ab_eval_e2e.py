"""End-to-end regression suite for the A/B LLM-agent eval harness (issue #37).

Covers the whole offline pipeline without model calls or network:

  * `scripts/ab_agent_eval.py --list-tasks` lists all four tasks;
  * a full `--runner mock --agents 3 --tracks worktree,sace` run writes a valid `results.json`
    (+ `report.md`) and prints the side-by-side Markdown table;
  * `ab_eval.sampler.ResourceSampler` records samples and joins its thread on `stop()`;
  * `ab_eval.stream_parser` + `ab_eval.pricing` reproduce hand-computed token / cost totals;
  * every task fixture's own `selftest` subcommand exits 0.

Run from the repository root together with the other suites:
  python3 -m unittest discover -s scripts/ab_eval -t scripts -p 'test_*.py' -v
"""
from __future__ import annotations
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
if str(Path(__file__).resolve().parent.parent) not in sys.path:  # direct runs: make ab_eval importable
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from ab_eval import pricing
from ab_eval.models import AgentTelemetry, ResourceSample
from ab_eval.sampler import ResourceSampler
from ab_eval.stream_parser import parse_lines, parse_stream


SCRIPTS_DIR = Path(__file__).resolve().parent.parent



REPO_ROOT = SCRIPTS_DIR.parent



CLI = SCRIPTS_DIR / "ab_agent_eval.py"



FIXTURES_DIR = SCRIPTS_DIR / "ab_eval" / "fixtures"



ALL_TASK_IDS = ("task1_same_file", "task2_refactor", "task3_bughunt", "task4_polyglot_contract",
                "task5_shared_interface")



MOCK_AGENTS = 3



# The headline per-track numbers every results.json must carry.
SUMMARY_FIELDS = ("total_tokens", "cost_usd", "wall_s", "cpu_s", "peak_rss_mb", "conflicts")



def run_python(args: list[str], *, timeout_s: float = 240.0) -> subprocess.CompletedProcess:
    """Run `python3 <args>` from the repo root, capturing text output."""
    return subprocess.run([sys.executable, *args], cwd=REPO_ROOT, capture_output=True, text=True,
                          timeout=timeout_s, env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"))



def describe(proc: subprocess.CompletedProcess) -> str:
    """Failure message with the tail of both output streams."""
    return (f"exit {proc.returncode}\n--- stdout ---\n{proc.stdout[-3000:]}"
            f"\n--- stderr ---\n{proc.stderr[-3000:]}")



class ListTasksCliTest(unittest.TestCase):
    def test_list_tasks_exits_zero_and_lists_all_registered_tasks(self) -> None:
        proc = run_python([str(CLI), "--list-tasks"], timeout_s=60)
        self.assertEqual(proc.returncode, 0, describe(proc))
        rows = [line.split("\t") for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual([row[0] for row in rows], list(ALL_TASK_IDS))
        for row in rows:
            self.assertEqual(len(row), 2, row)
            self.assertTrue(row[1].strip(), f"task {row[0]} has no title")

    def test_sace_adapter_defaults_and_overrides(self) -> None:
        from unittest.mock import patch

        from ab_eval.runners import SaceRunner

        defaults = ["python=builtin", "typescript=builtin", "sfc=builtin",
                    "config=builtin", "markdown=builtin"]
        with patch.dict(os.environ, {"PATH": ""}, clear=True):
            self.assertEqual(SaceRunner().adapters, defaults)
        with patch.dict(os.environ, {
            "PATH": "", "SACE_AB_ADAPTERS": "python=old; go=go-adapter ; python=new"
        }, clear=True):
            self.assertEqual(SaceRunner().adapters, ["python=new", *defaults[1:], "go=go-adapter"])

    def test_sace_agent_only_gets_the_sgp_shell_tool(self) -> None:
        from ab_eval import runners

        self.assertEqual(runners.SACE_AGENT_ARGS, (
            "--safe-mode", "--tools", "Bash", "--allowedTools", "Bash(sgp *)",
        ))
        self.assertEqual(runners.WORKTREE_AGENT_ARGS, (
            "--safe-mode", "--tools", ",".join(runners.WORKTREE_TOOLS),
            "--allowedTools", ",".join(runners.WORKTREE_TOOLS),
        ))

    def test_worktree_resolver_flag_and_finalize_wiring(self) -> None:
        from unittest.mock import patch

        import ab_agent_eval
        from ab_eval import fixtures, models

        parser = ab_agent_eval.build_parser()
        workspace = models.TrackWorkspace("worktree", "task1_same_file", Path("."))
        task = fixtures.load_tasks(["task1"])[0]
        with patch.dict(os.environ, {}, clear=True):
            for runner, flag, expected in (("claude", None, True),
                                           ("claude", "--worktree-resolver", True),
                                           ("claude", "--no-worktree-resolver", False),
                                           ("mock", "--worktree-resolver", True)):
                with self.subTest(runner=runner, flag=flag):
                    args = ["--runner", runner] + ([flag] if flag else [])
                    config = ab_agent_eval.config_from_args(parser.parse_args(args), parser)
                    self.assertEqual(config.worktree_resolver, expected)
                    with patch.object(fixtures, "merge_worktrees") as merge:
                        fixtures.finalize_track(workspace, task, config)
                    if runner == "mock":
                        merge.assert_not_called()
                    else:
                        merge.assert_called_once_with(workspace, task, config)

    def test_rust_adapter_prefers_server_sibling(self) -> None:
        from unittest.mock import patch

        from ab_eval.runners import SaceRunner

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            sibling = root / "sace-adapter-rs"
            fallback = bin_dir / sibling.name
            for path in (sibling, fallback):
                path.touch()
                path.chmod(0o755)
            with patch.dict(os.environ, {"PATH": str(bin_dir)}, clear=True):
                server = str(root / "sace-server")
                self.assertIn(f"rust={sibling.resolve()}", SaceRunner(server_bin=server).adapters)
                self.assertIn(f"rust={fallback.resolve()}", SaceRunner().adapters)

    def test_worktree_conflict_resolution_and_telemetry(self) -> None:
        from unittest.mock import patch

        from ab_eval import fixtures, models, runners

        task = fixtures.load_tasks(["task1"])[0]
        for enabled, resolves in ((True, True), (True, False), (False, False)):
            with self.subTest(enabled=enabled, resolves=resolves), tempfile.TemporaryDirectory() as tmp:
                repo = Path(tmp)
                git = runners.GIT
                runners._sh(git + ["init", "-q", "-b", "main"], cwd=repo)
                shared = repo / "shared.txt"
                shared.write_text("base\n", encoding="utf-8")
                runners._sh(git + ["add", "shared.txt"], cwd=repo)
                runners._sh(git + ["commit", "-qm", "base"], cwd=repo)
                runners._sh(git + ["switch", "-qc", "agent-0"], cwd=repo)
                shared.write_text("agent change\n", encoding="utf-8")
                runners._sh(git + ["commit", "-qam", "agent change"], cwd=repo)
                runners._sh(git + ["switch", "-q", "main"], cwd=repo)
                shared.write_text("main change\n", encoding="utf-8")
                runners._sh(git + ["commit", "-qam", "main change"], cwd=repo)

                workspace = models.TrackWorkspace("worktree", task.task_id, repo,
                                                  agent_dirs=[repo])
                config = models.EvalConfig(runner="claude", worktree_resolver=enabled)
                telemetry = models.AgentTelemetry("resolver-0", "worktree", task.task_id,
                                                  success=True, num_turns=3)

                def resolve(*args):
                    self.assertEqual(args[5], repo)
                    self.assertEqual(args[6], list(runners.WORKTREE_AGENT_ARGS))
                    self.assertIn("<<<<<<<", shared.read_text(encoding="utf-8"))
                    if resolves:
                        shared.write_text("main change\nagent change\n", encoding="utf-8")
                    return telemetry, {}

                with patch.object(runners, "agent_session", side_effect=resolve) as session:
                    stats = fixtures.finalize_track(workspace, task, config)
                self.assertEqual(session.call_count, int(enabled))
                self.assertEqual(stats, {"commits": int(resolves), "conflicts": 1,
                                         "retries": int(enabled), "wasted_turns": 3 * enabled})
                self.assertEqual(workspace.extra["resolver_agents"], [telemetry] if enabled else [])
                self.assertFalse((repo / ".git" / "MERGE_HEAD").exists())
                expected = "main change\nagent change\n" if resolves else "main change\n"
                self.assertEqual(shared.read_text(encoding="utf-8"), expected)

    def test_optional_tool_telemetry_preserves_schema_v1(self) -> None:
        events = [
            {"type": "assistant", "message": {"id": "a", "content": [
                {"type": "tool_use", "id": "tool-1", "name": "ToolSearch"},
            ]}},
            {"type": "result", "subtype": "success", "first_try_valid_call_rate": 0.75},
        ]
        args = {"agent_id": "a", "track": "sace", "task_id": "task1_same_file"}
        telemetry = parse_stream([json.dumps(event) for event in events], **args).to_dict()
        self.assertEqual(telemetry["tool_search_calls"], 1)
        self.assertEqual(telemetry["first_try_valid_call_rate"], 0.75)
        self.assertEqual(AgentTelemetry.from_dict(telemetry).to_dict(), telemetry)
        legacy = AgentTelemetry(**args).to_dict()
        self.assertNotIn("tool_search_calls", legacy)
        self.assertNotIn("first_try_valid_call_rate", legacy)

class SharedInterfaceFixtureTest(unittest.TestCase):
    def test_fixture_requires_all_independent_handlers_to_be_registered(self) -> None:
        from ab_eval import fixtures, models, runners

        task, = fixtures.load_tasks(["task5"])
        self.assertEqual(task.task_id, "task5_shared_interface")
        self.assertIn("agent index is 3", task.prompt_for(3))
        handlers = {
            "label": "normalize_slug(value)",
            "topic": "'topic:' + normalize_slug(value)",
            "email": "value.strip().lower()",
            "preview": "value.strip()[:12]",
            "word_count": "len(value.split())",
            "urgent": "value.strip().casefold() == 'high'",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "fixture"
            config = models.EvalConfig(agents=6)
            runners.write_fixture(task, root, git=False)
            self.assertTrue(fixtures.fixture_intact(root, task))
            self.assertFalse(fixtures.TASKS[task.task_id][1](root, config))
            fields = root / "text_fields.py"
            with fields.open("a", encoding="utf-8") as stream:
                stream.write("\n\ndef normalize_slug(value):\n    return '-'.join(value.casefold().split())\n")
            imports, entries = [], []
            for name, expression in handlers.items():
                helper = ", normalize_slug" if name in {"label", "topic"} else ""
                (root / f"handle_{name}.py").write_text(
                    f"from text_fields import require_text{helper}\n\n"
                    f"def handle(payload):\n    value = require_text(payload)\n    return {expression}\n",
                    encoding="utf-8")
                imports.append(f"    from handle_{name} import handle as {name}\n")
                entries.append(f"'{name}': {name}")
            dispatch = root / "dispatch.py"
            original = dispatch.read_text(encoding="utf-8")
            mapping = ", ".join(entries)
            dispatch.write_text(original.replace('    return {"ping": ping}',
                                                "".join(imports) + f'    return {{"ping": ping, {mapping}}}'),
                                encoding="utf-8")
            self.assertTrue(fixtures.TASKS[task.task_id][1](root, config))


class CoordinationScorecardTest(unittest.TestCase):
    def test_ingests_task_metadata_and_renders_json_and_markdown(self) -> None:
        from unittest.mock import Mock

        from ab_eval import models, report, runners

        task_id, ref = "task5_shared_interface", "ab-eval/trial"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            log = root / "agent-metrics.jsonl"
            def row(ts_ms, tool, session_id="s1", **fields):
                return json.dumps(dict(ts_ms=ts_ms, tool=tool, session_id=session_id, **fields))

            log.with_suffix(".jsonl.1").write_text("\n".join([
                row(10, "initialize"),
                row(12, "initialize", "s2"),
                row(15, "initialize", "harness", client_name="ab-eval-harness"),
                row(18, "read_container", branch=ref, sibling_additions_shown=4,
                    sibling_additions_reused=1),
            ]) + "\n", encoding="utf-8")
            log.write_text("\n".join([
                row(30, "rebase_tx", branch=ref, rebase_outcome="clean"),
                row(31, "rebase_tx", "s2", branch=ref, rebase_outcome="conflict"),
                row(40, "sgp", branch=ref, committed=True, written_symbols=3, duration_ms=10,
                    auto_rebase_retries=1, ok=True, two_phase_path="orthogonal"),
                row(45, "sgp", "s2", branch=ref, ok=False, error_code="invalid_op"),
                row(62, "commit", "s2", branch=ref, committed=True, written_symbols=7,
                    two_phase_path="fast_forward"),
                row(70, "commit", "harness", branch=ref, client_name="ab-eval-harness",
                    committed=True, written_symbols=50),
                row(71, "sgp", "other", branch="ab-eval/other", ok=True,
                    committed=True, written_symbols=100, auto_rebase_retries=20),
                '{"ts_ms":',
            ]), encoding="utf-8")
            cfg = models.EvalConfig(runner="claude", sace_url="http://example.test",
                                    sace_metrics_file=log)
            client = Mock(spec=runners.SgpClient)
            client.tool.return_value = {"seam_signals": [{"kind": "example"}],
                                        "needs_consolidation": True}
            track = models.TrackResult("sace", cfg.model)
            runners.record_coordination(track, task_id, client, ref, "base", [], root, cfg, 10)
            client.tool.assert_called_once_with("diff_refs", {
                "from": "base", "to": ref, "seam_signals": True,
            })
            run = models.RunReport("trial", cfg, "now", tracks=[track])
            json_path, md_path = report.write_outputs(run, root)
            score = json.loads(json_path.read_text())["tracks"][0]["coordination"][task_id]
            self.assertEqual(score, {
                "ttfc_p50_ms": 40,
                "clean_rebase_rate": 2 / 3,
                "sibling_reuse_rate": 0.25,
                "slice_granularity_p50": 3,
                "seam_signals_count": 1,
                "needs_consolidation": True,
                "sgp_auto_rebase_saves": 1,
                "first_try_valid_call_rate": 0.5,
                "mvcc_paths": {"fast_forward": 1, "orthogonal": 1},
            })
            self.assertEqual(report.load_results(json_path).tracks[0].coordination,
                             track.coordination)
            markdown = md_path.read_text()
            self.assertIn("## Coordination & SGP Scorecard", markdown)
            self.assertIn(f"| sace | {task_id} | 40 | 66.7% | 25.0% | 3 | 1 | yes | 1 | 50.0% |",
                          markdown)

    def test_legacy_results_and_seams_only(self) -> None:
        from ab_eval import models, report, runners

        track = models.TrackResult.from_dict({"track": "sace", "model": "example"})
        self.assertEqual(track.coordination, {})
        self.assertNotIn("coordination", track.to_dict())
        run = models.RunReport("trial", models.EvalConfig(), "now", tracks=[track])
        self.assertNotIn("Coordination & SGP Scorecard", report.render_markdown(run))
        score = runners.summarize_coordination(
            [], {"seam_signals": [], "needs_consolidation": False}, [])
        self.assertEqual(score.seam_signals_count, 0)
        self.assertIs(score.needs_consolidation, False)
        self.assertIsNone(score.ttfc_p50_ms)
        self.assertIsNone(score.sgp_auto_rebase_saves)


class ColdStartTest(unittest.TestCase):
    def test_cli_flags_preserve_default(self) -> None:
        from ab_agent_eval import build_parser, config_from_args

        parser = build_parser()
        for flags, expected in (([], False), (["--with-preamble"], False),
                                (["--zero-instructions"], True)):
            with self.subTest(flags=flags):
                cfg = config_from_args(parser.parse_args(flags), parser)
                self.assertIs(cfg.zero_instructions, expected)

    def test_sace_prompt_omits_workflow_during_cold_start(self) -> None:
        from unittest.mock import patch

        from ab_eval import models, runners

        task = models.TaskSpec("example", "Example", "Implement feature {agent_index}.",
                               check_command=["python3", "check.py", "{agents}"])
        for cold_start in (False, True):
            with self.subTest(cold_start=cold_start):
                config = models.EvalConfig(runner="claude", agents=4, zero_instructions=cold_start)
                workspace = models.TrackWorkspace(
                    "sace", task.task_id, Path("repo"), agent_dirs=[Path("cwd")], extra={
                        "sgp_envs": [{"SACE_SGP_SESSION": "session-0"}],
                        "ref": "trial", "agent_prompts": ["Overridden prompt."],
                    })
                with patch.object(runners, "run_process") as run:
                    runners.run_agent(config, workspace, task, 0)
                argv, cwd, _ = run.call_args.args
                prompt = argv[argv.index("-p") + 1]
                self.assertEqual(cwd, Path("cwd"))
                self.assertIn("Bash(sgp *)", argv)
                if cold_start:
                    self.assertEqual(prompt, "Agent index: 0 (of 4).\nTarget ref: trial.\n"
                                             "Check command: python3 check.py 4\n\n"
                                             "Overridden prompt.")
                    self.assertEqual(argv[argv.index("--setting-sources") + 1], "")
                    settings = json.loads(argv[argv.index("--settings") + 1])
                    self.assertFalse(settings["autoMemoryEnabled"])
                    self.assertIn("**/CLAUDE.md", settings["claudeMdExcludes"])
                else:
                    self.assertIn("sgp test -- python3 check.py 4", prompt)
                    self.assertIn("sgp tx rebase", prompt)
                    self.assertTrue(prompt.endswith("Overridden prompt."))
                    self.assertNotIn("--setting-sources", argv)

    def test_repository_and_worktrees_exclude_nested_instruction_files(self) -> None:
        from ab_eval import fixtures, models

        task = models.TaskSpec("example", "Example", "Implement a feature.", files={
            "AGENTS.md": "root instructions",
            "docs/CLAUDE.md": "nested instructions",
            ".claude/rules/python.md": "user rules",
            "docs/readme.md": "ordinary content",
        })
        with tempfile.TemporaryDirectory() as tmp:
            cfg = models.EvalConfig(runner="claude", agents=1, zero_instructions=True)
            ws = fixtures.prepare_track("worktree", task, cfg, Path(tmp) / "track")
            for cwd in (ws.root, ws.agent_dir(0)):
                self.assertFalse(list(cwd.rglob("AGENTS.md")))
                self.assertFalse(list(cwd.rglob("CLAUDE.md")))
                self.assertFalse((cwd / ".claude").exists())
                self.assertEqual((cwd / "docs/readme.md").read_text(), "ordinary content")

    def test_sgp_cold_start_uses_repo_endpoint_and_omits_instruction_file(self) -> None:
        from unittest.mock import patch

        from ab_eval import fixtures, models

        task, = fixtures.load_tasks(["task5"])
        endpoint = "https://example.test/v1/repos/candidate/sgp?repo=ignored"
        config = models.EvalConfig(runner="claude", agents=1, sace_url=endpoint, zero_instructions=True)
        with (tempfile.TemporaryDirectory() as tmp,
              patch.object(fixtures.runners, "_read_token", return_value="test-token"),
              patch.object(fixtures.shutil, "which", return_value="/bin/sgp"),
              patch.object(fixtures, "sace_client") as client):
            workspace = fixtures.prepare_track("sace", task, config, Path(tmp) / "task")
            self.assertEqual(workspace.sace_url, endpoint)
            env, = workspace.extra["sgp_envs"]
            self.assertEqual(env["SACE_URL"], "https://example.test")
            self.assertEqual(env["SACE_REPO"], "candidate")
            self.assertEqual(env["SACE_AB_REF"], workspace.extra["ref"])
            self.assertFalse((workspace.agent_dir(0) / "AGENTS.md").exists())
            client.return_value.tool.assert_any_call("head", {"ref": env["SACE_AB_REF"]})


class OracleBenchmarkTest(unittest.TestCase):
    """Offline coverage for the direct SGP track and held-out grading."""

    def setUp(self) -> None:
        from ab_eval import models

        self.task = models.TaskSpec(
            "example", "Example", "Implement a feature.",
            files={"feature.py": "VALUE = 0\n", "tests/test_baseline.py": "assert 1 == 1\n",
                   "tests/legacy.rs": "#[test] fn baseline() { assert_eq!(1, 1); }\n"},
            oracle_files={"held_out.py": "from feature import VALUE\nassert VALUE == 1\n"},
            oracle_command=[sys.executable, "held_out.py"],
            p2p_command=[sys.executable, "tests/test_baseline.py"],
            reference_files={"feature.py": "VALUE = 1\n"})

    def test_oracle_grades_detached_copy_and_reports_hashes(self) -> None:
        import hashlib
        from ab_eval import runners

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "integrated"
            runners.write_fixture(self.task, root, git=False)
            (root / "feature.py").write_text(self.task.reference_files["feature.py"])
            verdict = runners.grade_with_oracles(root, self.task, self.task.files)
            self.assertTrue(verdict.passed)
            self.assertFalse((root / "held_out.py").exists())
            digest = hashlib.sha256(self.task.oracle_files["held_out.py"].encode()).hexdigest()
            self.assertEqual(verdict.oracle_sha256, {"held_out.py": digest})

    def test_oracle_rejects_escape_and_symlink(self) -> None:
        from dataclasses import replace
        from ab_eval import runners

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "integrated"
            runners.write_fixture(self.task, root, git=False)
            (root / "escape").symlink_to(temporary, target_is_directory=True)
            for path in ("../oracle.py", str(Path(temporary) / "oracle.py"), "escape/oracle.py"):
                with self.subTest(path=path), self.assertRaises(ValueError):
                    runners.grade_with_oracles(
                        root, replace(self.task, oracle_files={path: ""}), self.task.files)
            self.assertFalse((Path(temporary) / "oracle.py").exists())

    def test_oracle_rejects_baseline_test_tampering(self) -> None:
        from ab_eval import runners

        for name, changed in (
            ("tests/legacy.rs", "#[ignore]\n" + self.task.files["tests/legacy.rs"]),
            ("tests/test_baseline.py", "@unittest.skip('disabled')\n"),
            ("tests/test_baseline.py", "assert True\n"),
            ("tests/test_baseline.py", None),
        ):
            with self.subTest(name=name, changed=changed), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp) / "integrated"
                runners.write_fixture(self.task, root, git=False)
                if changed is None:
                    (root / name).unlink()
                else:
                    (root / name).write_text(changed)
                verdict = runners.grade_with_oracles(root, self.task, self.task.files)
                self.assertFalse(verdict.existing_tests_intact)
                self.assertFalse(verdict.passed)
                self.assertIn(name, verdict.detail)

    def test_preflight_requires_baseline_failure_and_reference_success(self) -> None:
        from dataclasses import replace
        from ab_eval import runners

        verdict = runners.preflight_validate_oracle(self.task)
        for field in ("passed", "baseline_f2p_failed", "baseline_p2p_passed",
                      "reference_f2p_passed", "reference_p2p_passed"):
            self.assertIs(verdict[field], True)
        for task in (
            replace(self.task, oracle_files={"held_out.py": "assert True\n"}),
            replace(self.task, reference_files={"feature.py": "VALUE = -1\n"}),
            replace(self.task, p2p_command=[sys.executable, "-c", "raise SystemExit(1)"]),
        ):
            self.assertFalse(runners.preflight_validate_oracle(task)["passed"])

    def test_live_sgp_workspace_uses_cli_and_isolated_sessions(self) -> None:
        from unittest.mock import patch
        from ab_eval import fixtures, models, runners

        endpoint = "http://127.0.0.1:9842/v1/repos/custom/sgp"
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            token_file = root / "token"
            token_file.write_text("fixture-token")
            config = models.EvalConfig(runner="claude", sace_url=endpoint,
                                       sace_token_file=token_file, agents=2)
            with (patch.object(fixtures.shutil, "which", return_value="/bin/sgp"),
                  patch.object(runners.subprocess, "run") as cli):
                cli.return_value = subprocess.CompletedProcess(
                    [], 0, json.dumps({"ok": True, "result": {"steps": [
                        {"result": {"commit_id": "baseline"}}]}}), "")
                workspace = fixtures.prepare_track("sace", self.task, config, root / "track")
                self.assertEqual(cli.call_count, 2)
                argv = cli.call_args.args[0]
                self.assertEqual(argv[0], str(Path("/bin/sgp").resolve()))
                self.assertIn("--no-tx", argv)
                self.assertIn("custom", argv)
                self.assertEqual(workspace.extra["base_commit"], "baseline")
            with patch.object(runners, "run_process") as process:
                runners.run_agent(config, workspace, self.task, 0)
                runners.run_agent(config, workspace, self.task, 1)
            first, second = process.call_args_list
            argv, cwd, _ = first.args
            self.assertIn("Bash(sgp *)", argv)
            self.assertIn("--safe-mode", argv)
            self.assertEqual(argv[argv.index("--tools") + 1], "Bash")
            self.assertEqual(argv[argv.index("--allowedTools") + 1], "Bash(sgp *)")
            self.assertIn("sgp hook-guard", (cwd / "AGENTS.md").read_text())
            env = first.kwargs["env"]
            self.assertEqual(env["SACE_URL"], "http://127.0.0.1:9842")
            self.assertEqual(env["SACE_REPO"], "custom")
            self.assertEqual(env["SACE_AGENT"], "agent-0")
            self.assertEqual(Path(env["SACE_TOKEN_FILE"]).read_text().strip(), "fixture-token")
            self.assertNotEqual(env["SACE_SGP_SESSION"], second.kwargs["env"]["SACE_SGP_SESSION"])

    def test_phase_timers_oracle_roundtrip_and_scorecards(self) -> None:
        from types import SimpleNamespace
        from unittest.mock import Mock, patch
        from ab_agent_eval import run_track
        from ab_eval import models, report

        config = models.EvalConfig(git_sha="fixture-sha", instance_type="offline-test")
        verdict = models.OracleVerdict(True, True, True, {"held_out.py": "a" * 64})
        workspace = models.TrackWorkspace("worktree", self.task.task_id, Path("repo"),
                                          extra={"oracle_verdict": verdict})
        components = SimpleNamespace(
            fixtures=SimpleNamespace(prepare_track=Mock(return_value=workspace),
                                     finalize_track=Mock(return_value={}),
                                     verify_task=Mock(return_value=True),
                                     teardown_track=Mock()),
            sampler=SimpleNamespace(ResourceSampler=Mock()))
        components.sampler.ResourceSampler.return_value.stop.return_value = []
        components.sampler.ResourceSampler.return_value.overhead_cpu_s = 0.0
        agent = AgentTelemetry("agent-0", "worktree", self.task.task_id, wall_s=2)
        ticks = [0, 1, 3, 4, 8, 9, 12, 13, 18, 20]
        with (patch("ab_agent_eval.time", SimpleNamespace(monotonic=Mock(side_effect=ticks))),
              patch("ab_agent_eval.run_agents", return_value=[agent])):
            track = run_track(components, "worktree", [self.task], config, Path("scratch"))
        phase = track.phase_timings[self.task.task_id]
        self.assertEqual(phase, models.PhaseTimings(2, 4, 3, 5, 17, None, 2000, 2000))
        self.assertEqual(track.summary()["total_to_green_s"], 17)
        with tempfile.TemporaryDirectory() as temporary:
            run = models.RunReport("test", config, "now", tasks=[self.task], tracks=[track])
            json_path, report_path, scorecard = report.write_report(run, Path(temporary))
            restored = report.load_results(json_path)
            self.assertEqual(restored.tracks[0].phase_timings, track.phase_timings)
            self.assertEqual(restored.tracks[0].oracle_verdicts, track.oracle_verdicts)
            self.assertNotIn("VALUE == 1", json_path.read_text())
            for markdown in (report_path, scorecard):
                text = markdown.read_text()
                for value in ("fixture-sha", "offline-test", "Total to green (s)", "a" * 64):
                    self.assertIn(value, text)


class MockRunEndToEndTest(unittest.TestCase):
    """One real CLI run (mock runner, both tracks, every task) shared by the assertions below."""

    proc: subprocess.CompletedProcess
    results: dict
    run_dir: Path

    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory(prefix="ab-eval-e2e-")
        root = Path(cls._tmp.name)
        cls.out_dir, cls.work_dir = root / "out", root / "work"
        cls.proc = run_python([
            str(CLI), "--runner", "mock", "--agents", str(MOCK_AGENTS),
            "--tracks", "worktree,sace", "--out-dir", str(cls.out_dir),
            "--work-dir", str(cls.work_dir), "--sample-interval", "0.2"])
        runs = sorted(cls.out_dir.glob("*/results.json"))
        cls.run_dir = runs[0].parent if len(runs) == 1 else None
        cls.results = json.loads(runs[0].read_text(encoding="utf-8")) if len(runs) == 1 else {}

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmp.cleanup()

    def track(self, name: str) -> dict:
        by_name = {t["track"]: t for t in self.results.get("tracks", [])}
        self.assertIn(name, by_name)
        return by_name[name]

    def test_cli_exits_zero(self) -> None:
        self.assertEqual(self.proc.returncode, 0, describe(self.proc))

    def test_writes_exactly_one_results_json_and_report_md(self) -> None:
        self.assertIsNotNone(self.run_dir, describe(self.proc))
        self.assertTrue((self.run_dir / "report.md").is_file())
        self.assertTrue(self.work_dir.is_dir(), "--work-dir was not used for the workspaces")

    def test_results_config_records_the_run(self) -> None:
        cfg = self.results["config"]
        self.assertEqual(cfg["runner"], "mock")
        self.assertEqual(cfg["agents"], MOCK_AGENTS)
        self.assertEqual(cfg["tracks"], ["worktree", "sace"])
        self.assertEqual([t["task_id"] for t in self.results["tasks"]], list(ALL_TASK_IDS))
        self.assertEqual([t["track"] for t in self.results["tracks"]], ["worktree", "sace"])
        self.assertIsInstance(self.results["schema_version"], int)

    def test_track_summaries_have_valid_headline_fields(self) -> None:
        for name in ("worktree", "sace"):
            with self.subTest(track=name):
                track = self.track(name)
                self.assertIsNone(track["error"])
                summary = track["summary"]
                for key in SUMMARY_FIELDS:
                    self.assertIn(key, summary)
                    self.assertIsInstance(summary[key], (int, float), key)
                    self.assertNotIsInstance(summary[key], bool, key)
                    self.assertGreaterEqual(summary[key], 0, key)
                self.assertIsInstance(summary["total_tokens"], int)
                self.assertIsInstance(summary["conflicts"], int)
                self.assertGreater(summary["total_tokens"], 0)
                self.assertGreater(summary["cost_usd"], 0)
                self.assertGreater(summary["peak_rss_mb"], 0)
                self.assertGreater(summary["sample_count"], 0)
                # Summary agrees with the raw track fields it is derived from.
                self.assertEqual(summary["wall_s"], track["wall_s"])
                self.assertEqual(summary["cpu_s"], track["cpu_s"])
                self.assertEqual(summary["conflicts"], track["conflicts"])
                self.assertEqual(len(track["samples"]), summary["sample_count"])

    def test_every_task_and_agent_passed(self) -> None:
        for name in ("worktree", "sace"):
            with self.subTest(track=name):
                track = self.track(name)
                self.assertEqual(track["task_results"], {t: True for t in ALL_TASK_IDS})
                self.assertEqual(len(track["agents"]), MOCK_AGENTS * len(ALL_TASK_IDS))
                summary = track["summary"]
                self.assertEqual((summary["tasks_passed"], summary["tasks_total"]), (len(ALL_TASK_IDS), len(ALL_TASK_IDS)))
                self.assertEqual(summary["agents_ok"], summary["agents_total"])
                self.assertEqual(summary["success_rate"], 1.0)

    def test_total_tokens_is_the_sum_over_agents(self) -> None:
        for name in ("worktree", "sace"):
            with self.subTest(track=name):
                track = self.track(name)
                agents = [AgentTelemetry.from_dict(a) for a in track["agents"]]
                self.assertEqual(track["summary"]["total_tokens"],
                                 sum(a.total_tokens for a in agents))
                self.assertTrue(all(a.success for a in agents))

    def test_comparison_worktree_vs_sace(self) -> None:
        comparisons = self.results["comparisons"]
        self.assertEqual(len(comparisons), 1)
        comparison = comparisons[0]
        self.assertEqual((comparison["baseline_track"], comparison["candidate_track"]),
                         ("worktree", "sace"))
        metrics = {m["metric"]: m for m in comparison["metrics"]}
        baseline, candidate = self.track("worktree")["summary"], self.track("sace")["summary"]
        for key in SUMMARY_FIELDS:
            with self.subTest(metric=key):
                self.assertIn(key, metrics)
                self.assertEqual(metrics[key]["baseline"], baseline[key])
                self.assertEqual(metrics[key]["candidate"], candidate[key])

    def test_markdown_table_has_worktree_and_sace_columns(self) -> None:
        stdout = self.proc.stdout
        self.assertIn("| Metric | worktree | sace | delta | sace / worktree | Better |", stdout)
        for label in ("Total tokens", "Cost (USD)", "Wall-clock (s)", "CPU-seconds",
                      "Peak RAM (MB, process tree)", "Conflicts"):
            self.assertIn(f"| {label} |", stdout)
        self.assertIn("MOCK runner", stdout)
        report_md = (self.run_dir / "report.md").read_text(encoding="utf-8")
        self.assertEqual(report_md.strip(), stdout.strip())



class ResourceSamplerTest(unittest.TestCase):
    def test_start_stop_records_samples_and_joins_its_thread(self) -> None:
        before = {t.ident for t in threading.enumerate()}
        with tempfile.TemporaryDirectory(prefix="ab-eval-sampler-") as tmp:
            blob = Path(tmp) / "worktree" / "blob.bin"
            blob.parent.mkdir()
            blob.write_bytes(os.urandom(256 * 1024))
            sampler = ResourceSampler([blob.parent], interval_s=0.05)
            sampler.start()
            self.assertTrue(sampler.is_alive())
            time.sleep(0.4)
            samples = sampler.stop()
        self.assertFalse(sampler.is_alive())
        self.assertEqual({t.ident for t in threading.enumerate()} - before, set(),
                         "ResourceSampler leaked a thread")
        self.assertFalse(any(t.name.startswith("host-sampler") for t in threading.enumerate()))
        self.assertGreaterEqual(len(samples), 2)
        times = [s.t_s for s in samples]
        self.assertEqual(times, sorted(times))
        for s in samples:
            self.assertIsInstance(s, ResourceSample)
            self.assertGreaterEqual(s.t_s, 0)
            self.assertGreater(s.rss_mb, 0)
            self.assertGreaterEqual(s.procs, 1)
            self.assertGreaterEqual(s.tree_cpu_s, 0)
            self.assertGreater(s.disk_mb, 0)
            self.assertIsNone(s.server_rss_mb)
        self.assertGreaterEqual(sampler.overhead_cpu_s, 0.0)
        summary = sampler.summary()
        self.assertEqual(summary["samples"], len(samples))
        self.assertEqual(summary["sample_errors"], 0, summary["last_error"])
        # A second stop() is a no-op that returns the same ticks.
        self.assertEqual(len(sampler.stop()), len(samples))

    def test_stop_without_start_returns_no_samples(self) -> None:
        sampler = ResourceSampler([], interval_s=0.05)
        self.assertEqual(sampler.stop(), [])
        self.assertFalse(sampler.is_alive())



def hand_transcript(*, with_result: bool = True) -> list[str]:
    """A tiny stream-json transcript with hand-checkable totals: uncached input 1,000, output 500,
    cache reads 20,000, cache writes 3,000 (1,000 of them 1-hour TTL). `msg_1` is split over two
    lines (the parser must count it once, taking the larger output count)."""
    usage_1 = {"input_tokens": 600, "output_tokens": 100, "cache_read_input_tokens": 20000,
               "cache_creation_input_tokens": 3000,
               "cache_creation": {"ephemeral_1h_input_tokens": 1000,
                                  "ephemeral_5m_input_tokens": 2000}}

    def assistant(msg_id: str, content: list, usage: dict) -> str:
        return json.dumps({"type": "assistant", "session_id": "s-e2e", "parent_tool_use_id": None,
                           "message": {"id": msg_id, "model": "claude-opus-5-5",
                                       "role": "assistant", "content": content, "usage": usage}})

    lines = [
        json.dumps({"type": "system", "subtype": "init", "model": "claude-opus-5-5",
                    "session_id": "s-e2e"}),
        assistant("msg_1", [{"type": "text", "text": "listing"}], usage_1),
        assistant("msg_1", [{"type": "tool_use", "id": "tu1", "name": "Bash",
                             "input": {"command": "ls"}}], dict(usage_1, output_tokens=300)),
        json.dumps({"type": "user", "session_id": "s-e2e", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "tu1", "content": "a.py", "is_error": False}]}}),
        assistant("msg_2", [{"type": "text", "text": "done"}],
                  {"input_tokens": 400, "output_tokens": 200}),
    ]
    if with_result:
        lines.append(json.dumps({
            "type": "result", "subtype": "success", "is_error": False, "session_id": "s-e2e",
            "num_turns": 2, "duration_ms": 1500, "duration_api_ms": 1200,
            "total_cost_usd": 0.036, "result": "done",
            "usage": {"input_tokens": 1000, "output_tokens": 500,
                      "cache_read_input_tokens": 20000, "cache_creation_input_tokens": 3000,
                      "cache_creation": {"ephemeral_1h_input_tokens": 1000}}}))
    return lines



# Hand-computed from the list prices in ab_eval.pricing (USD per MTok) for hand_transcript():
#   Opus 5.5:   1000*4    + 500*20  + 20000*0.20 + 2000*5.00  + 1000*8.00 = 36,000 / 1e6
#   Sonnet 5.5: 1000*2    + 500*10  + 20000*0.10 + 2000*2.50  + 1000*4.00 = 18,000 / 1e6
#   Haiku 5.5:  1000*0.10 + 500*0.5 + 20000*0.01 + 2000*0.125 + 1000*0.20 =  1,000 / 1e6
HAND_COST_USD = {"claude-opus-5-5": 0.036, "claude-sonnet-5-5": 0.018, "claude-haiku-5-5": 0.001}



class StreamParserPricingTest(unittest.TestCase):
    def assert_hand_usage(self, usage) -> None:
        self.assertEqual(usage.input_tokens, 1000)
        self.assertEqual(usage.output_tokens, 500)
        self.assertEqual(usage.cache_read_input_tokens, 20000)
        self.assertEqual(usage.cache_creation_input_tokens, 3000)
        self.assertEqual(usage.cache_creation_1h_input_tokens, 1000)
        self.assertEqual(usage.total_tokens, 24500)

    def test_result_and_message_usage_match_hand_totals(self) -> None:
        m = parse_lines(hand_transcript())
        self.assertEqual((m.usage_source, m.complete, m.llm_turns), ("result", True, 2))
        self.assert_hand_usage(m.usage)
        self.assert_hand_usage(m.message_usage)
        self.assertEqual((m.tool_calls, m.tool_results, m.tool_errors), (1, 1, 0))
        self.assertEqual(m.total_cost_usd, 0.036)

    def test_killed_run_falls_back_to_the_same_message_totals(self) -> None:
        m = parse_lines(hand_transcript(with_result=False))
        self.assertEqual((m.usage_source, m.complete), ("messages", False))
        self.assertIsNone(m.total_cost_usd)
        self.assert_hand_usage(m.usage)

    def test_estimated_cost_matches_hand_computation_per_model(self) -> None:
        u = parse_lines(hand_transcript()).usage
        for model, expected in HAND_COST_USD.items():
            with self.subTest(model=model):
                cost = pricing.estimate_cost_usd(
                    model, u.input_tokens, u.output_tokens, u.cache_read_input_tokens,
                    u.cache_creation_input_tokens,
                    cache_creation_1h_tokens=u.cache_creation_1h_input_tokens)
                self.assertAlmostEqual(cost, expected, places=9)
        self.assertAlmostEqual(pricing.estimate_cost_usd(
            "opus", 1000, 500, 20000, 3000, cache_creation_1h_tokens=1000, fast_mode=True),
            0.072, places=9)

    def test_estimate_from_usage_reads_the_result_usage_dict(self) -> None:
        usage = json.loads(hand_transcript()[-1])["usage"]
        self.assertAlmostEqual(pricing.estimate_from_usage("claude-opus-5-5", usage), 0.036,
                               places=9)
        self.assertAlmostEqual(pricing.estimate_from_usage(
            "claude-opus-5-5", dict(usage, speed="fast")), 0.072, places=9)

    def test_parse_stream_telemetry_reports_and_estimates_the_same_cost(self) -> None:
        t = parse_stream(hand_transcript(), agent_id="a0", track="sace", task_id="task1_same_file",
                         model="claude-opus-5-5")
        self.assertEqual((t.agent_id, t.track, t.task_id), ("a0", "sace", "task1_same_file"))
        self.assertEqual((t.input_tokens, t.output_tokens), (1000, 500))
        self.assertEqual((t.cache_read_input_tokens, t.cache_creation_input_tokens), (20000, 3000))
        self.assertEqual(t.cache_creation_1h_input_tokens, 1000)
        self.assertEqual(t.total_tokens, 24500)
        self.assertEqual((t.num_turns, t.total_tool_calls, t.tool_errors), (2, 1, 0))
        self.assertEqual(t.reported_cost_usd, 0.036)
        self.assertAlmostEqual(t.estimated_cost_usd, 0.036, places=9)
        self.assertTrue(t.success)

    def test_list_price_rates_and_guards(self) -> None:
        mtok = 1_000_000
        self.assertAlmostEqual(pricing.estimate_cost_usd("claude-opus-5-5", mtok), 4.0)
        self.assertAlmostEqual(pricing.estimate_cost_usd("claude-opus-5-5", 0, mtok), 20.0)
        self.assertAlmostEqual(pricing.estimate_cost_usd("claude-haiku-5-5", mtok, mtok,
                                                         long_context=True), 3.0)
        self.assertEqual(pricing.normalize_model("anthropic.claude-opus-5-5[1m]"),
                         "claude-opus-5-5")
        self.assertEqual(pricing.fast_mode_models(), ["claude-opus-5-5"])
        with self.assertRaises(ValueError):
            pricing.estimate_cost_usd("claude-sonnet-5-5", 1, fast_mode=True)
        with self.assertRaises(ValueError):
            pricing.estimate_cost_usd("claude-opus-5-5", -1)
        with self.assertRaises(KeyError):
            pricing.estimate_cost_usd("not-a-model", 1)



# Each task module's own `selftest` subcommand, with flags that keep it fast and hermetic:
# task1 grades Python only (no cargo / node needed), task3 uses a small repo and scale check,
# task4 skips the Rust / TypeScript toolchains.
FIXTURE_SELFTESTS: dict[str, list[str]] = {
    "task1": ["task1_same_file.py", "selftest", "--languages", "python"],
    "task2": ["task2_refactor.py", "selftest"],
    "task3": ["task3_bughunt.py", "selftest", "--repo-files", "60", "--scale-files", "500"],
    "task4": ["task4_polyglot.py", "selftest", "--toolchains", "off"],
}



class FixtureSelfTestTest(unittest.TestCase):
    def run_selftest(self, task: str) -> None:
        script, *args = FIXTURE_SELFTESTS[task]
        proc = run_python([str(FIXTURES_DIR / script), *args])
        self.assertEqual(proc.returncode, 0, describe(proc))

    def test_task1_same_file_selftest(self) -> None:
        self.run_selftest("task1")

    def test_task2_refactor_selftest(self) -> None:
        self.run_selftest("task2")

    def test_task3_bughunt_selftest(self) -> None:
        self.run_selftest("task3")

    def test_task4_polyglot_selftest(self) -> None:
        self.run_selftest("task4")
