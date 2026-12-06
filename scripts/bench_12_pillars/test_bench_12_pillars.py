"""Unit and mock CLI coverage for the 12-pillar benchmark."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from itertools import product
from pathlib import Path

from scripts.bench_12_pillars.pillars import GROUPS, PILLARS, REGISTRY
from scripts.bench_12_pillars.pillars.core_pillars import caller_fixture, caller_scores, contract_matches, numeric, sace_call
from scripts.bench_12_pillars.pillars.db_pillars import fixture_policy_violation, policy_fixture, spurious_diff_lines, speculative_fixture
from scripts.bench_12_pillars.pillars.swarm_pillars import effective_cost, feature_assignment, seam_counts, seam_fixture
from contextlib import contextmanager
from unittest.mock import Mock, patch
from scripts.bench_12_pillars import cli, runners
from scripts.bench_12_pillars.models import (
    BenchmarkReport, BenchmarkRow, ClientKind, PillarId, PillarMetrics, RepoKind, TrackKind,
)
from scripts.bench_12_pillars.report import write_report
import re
import os
import shutil
from dataclasses import fields as dataclass_fields
from scripts.bench_12_pillars.holdouts import analyze_diff, count_holdout_tests, count_lint_findings
from scripts.bench_12_pillars.holdouts import holdout_for, holdout_metrics
from scripts.bench_12_pillars.judge import judge_client_for, parse_judgement, run_blind_judge, sanitize_diff
from scripts.bench_12_pillars.judge import write_blind_pair
from scripts.bench_12_pillars.pillars.core_pillars import coding_task
from scripts.bench_12_pillars import hammer
from scripts.bench_12_pillars.holdouts import CODING_PILLARS, HOLDOUTS, is_test_path
from scripts.bench_12_pillars.models import RunMetadata
from scripts.bench_12_pillars.pillars.core_pillars import exported_diff, review_task
from scripts.bench_12_pillars.report import aggregate_repeats, render_eval_doc, render_markdown
from scripts.bench_12_pillars.runners import RunContext
from collections import Counter

ENTRY_POINT = Path(__file__).resolve().parent.parent / "run_12_pillar_bench.py"

TRACKS = ("worktree", "sace_sgp")

class MetricsTests(unittest.TestCase):
    def test_caller_scores_exact_partial_and_disjoint_sets(self):
        self.assertEqual(caller_scores(["a", "a", "b"], ["a", "b"]), (1., 1., 1.))
        self.assertEqual(caller_scores(["a", "decoy"], ["b"]), (0., 0., 0.))
        precision, recall, f1 = caller_scores(["a", "b", "decoy"], ["a", "b", "c", "d"])
        self.assertAlmostEqual(precision, 2 / 3)
        self.assertAlmostEqual(recall, 1 / 2)
        self.assertAlmostEqual(f1, 4 / 7)

    def test_caller_scores_empty_sets(self):
        self.assertEqual(caller_scores([], []), (1., 1., 1.))
        self.assertEqual(caller_scores([], ["a"]), (0., 0., 0.))
        self.assertEqual(caller_scores(["a"], []), (0., 0., 0.))

    def test_caller_contract_requires_target_signature(self):
        self.assertTrue(contract_matches(RepoKind.AXUM, "Policy::classify(&self) -> u16"))
        self.assertFalse(contract_matches(RepoKind.AXUM, "classify(&self) -> u32"))
        self.assertTrue(contract_matches(RepoKind.HONO, "export function classify(): number"))
        self.assertFalse(contract_matches(RepoKind.HONO, "function classify(reason: string): number"))
        self.assertFalse(contract_matches(RepoKind.HONO, None))

    def test_caller_fixture_identifies_calls_without_decoy(self):
        for repo in RepoKind:
            with self.subTest(repo=repo.value):
                target, files, truth = caller_fixture(repo)
                self.assertIn(target.split("::")[0], files)
                self.assertEqual(len(truth), 3)
                for identity in truth:
                    path, name = identity.split("::")
                    self.assertTrue(any(name in declaration for declaration in files[path][1]))
                self.assertFalse(any("::decoy" in name for name in truth))

    def test_effective_cost_uses_landed_count_including_overhead(self):
        self.assertAlmostEqual(effective_cost(2.10 + 0.20 + 0.10, 6), 0.40)
        self.assertIsNone(effective_cost(2.10, 0))
        self.assertIsNone(effective_cost(None, 1))
        self.assertEqual(effective_cost(0.0, 2), 0.0)

    def test_swarm_plan_reserves_one_fifth_for_shared_hubs(self):
        for count in (10, 20):
            with self.subTest(count=count):
                plan = feature_assignment(count)
                self.assertEqual(len({identifier for identifier, _, _ in plan}), count)
                self.assertEqual(sum(shared for _, _, shared in plan), count // 5)
        with self.assertRaises(ValueError):
            feature_assignment(21)

    def test_post_hoc_policy_catches_all_five_planted_violations(self):
        for repo in RepoKind:
            fixture = policy_fixture(repo)
            self.assertEqual(len(fixture), 5)
            for rule, (_, control, candidate) in fixture.items():
                with self.subTest(repo=repo.value, rule=rule):
                    self.assertFalse(fixture_policy_violation(rule, control, control, repo))
                    self.assertTrue(fixture_policy_violation(rule, control, candidate, repo))

    def test_seam_fixture_counts_duplicate_and_dead_declarations(self):
        for repo in RepoKind:
            with self.subTest(repo=repo.value):
                sources = [header + "".join(bodies)
                           for files, _ in seam_fixture(repo)
                           for header, bodies in files.values()]
                duplicates, unused, lines = seam_counts(sources)
                self.assertEqual((duplicates, unused), (2, 3))
                self.assertGreater(lines, 0)

    def test_zero_churn_for_exact_sparse_export(self):
        before = {"src/edit": b"old\n", "README": b"intro\n", "old-test": b"test\n"}
        intentional = {"src/edit": b"new\n", "old-test": None, "new-test": b"test\n"}
        self.assertEqual(spurious_diff_lines(before, intentional, intentional), 0)
        self.assertEqual(spurious_diff_lines(before, {**intentional, "README": b"intro\n"}, intentional), 0)

    def test_churn_detects_extra_edit_crlf_and_missing_expected_file(self):
        before = {"README": b"intro\r\n", "src/edit": b"old\n"}
        intentional = {"src/edit": b"new\n"}
        self.assertEqual(spurious_diff_lines(before, {}, intentional), 2)
        self.assertEqual(
            spurious_diff_lines(before, {**intentional, "README": b"intro\n"}, intentional),
            2,
        )
        self.assertGreater(spurious_diff_lines(before, {**intentional, "empty": b""}, intentional), 0)

    def test_numeric_validation_rejects_nonfinite_negative_and_boolean_counts(self):
        for value in (True, float("inf"), float("nan"), -1, "100"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                numeric({"value": value}, "value", count=True)
        self.assertEqual(numeric({"value": 10}, "value", count=True), 10)
        self.assertEqual(numeric({"value": 1.5}, "value"), 1.5)

    def test_live_sgp_error_envelopes_are_not_measurements(self):
        endpoint = Mock()
        endpoint.call.return_value = {"ok": True, "result": {"passed": False}}
        self.assertEqual(sace_call(endpoint, "run_tests", {}), {"passed": False})
        endpoint.call.return_value = {"ok": False, "error": {"message": "unsupported tool"}}
        with self.assertRaisesRegex(RuntimeError, "unsupported tool"):
            sace_call(endpoint, "run_tests", {})

    def test_speculative_fixtures_verifies_bug_and_positive_control(self):
        for repo in RepoKind:
            path, _, stub, test, command = speculative_fixture(repo)
            self.assertIn("without", stub)
            self.assertIn("/abc///", test)
            self.assertIn("preserves", test)
            self.assertTrue(any("benchmark" in arg for arg in command))
            self.assertFalse(Path(path).is_absolute())

class CorpusTests(unittest.TestCase):
    def cli(self, *arguments):
        process = subprocess.run(
            [sys.executable, str(ENTRY_POINT), *arguments],
            capture_output=True, text=True, timeout=30, check=False,
        )
        self.assertEqual(process.returncode, 0, process.stderr)
        return process.stdout

    def test_registry_has_exact_pillar_ids_and_disjoint_groups(self):
        self.assertIs(PILLARS, REGISTRY)
        self.assertEqual(tuple(PILLARS), tuple(PillarId))
        self.assertEqual(set(GROUPS["all"]), set(PillarId))
        self.assertFalse(set(GROUPS["core"]) & set(GROUPS["swarm"]))
        self.assertEqual(set(GROUPS["core"]) | set(GROUPS["swarm"]), set(PillarId))
        for identifier, spec in PILLARS.items():
            self.assertEqual(identifier, spec.id)
            self.assertIn(identifier, GROUPS[spec.group])
            self.assertTrue(callable(spec.run))

    def test_list_pillars_without_repo_setup(self):
        lines = self.cli("--list-pillars").splitlines()
        self.assertEqual(len(lines), 12)
        self.assertEqual([line.split()[0] for line in lines], [p.value for p in PillarId])
        for pillar, line in zip(PillarId, lines, strict=True):
            self.assertIn(PILLARS[pillar].title, line)

    def test_mock_end_to_end_all_pillars_repos_tracks_and_clients(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            out = self.cli(
                "--runner", "mock", "--pillars", "all", "--repos", "axum,hono",
                "--tracks", ",".join(TRACKS), "--clients", "claude,codex",
                "--agents", "10,20", "--stress-agents", "5,10,20,35,50",
                "--out-dir", str(root),
            )
            self.assertIn("report.md", out)
            self.assertIn("results.json", out)
            self.assertFalse((root / "repos").exists())
            raw = json.loads((root / "results.json").read_text(encoding="utf-8"))
            markdown = (root / "report.md").read_text(encoding="utf-8")

        from scripts.bench_12_pillars.pillars import pillar_needs_llm

        report = BenchmarkReport.from_dict(raw)
        self.assertTrue(report.synthetic)
        self.assertTrue(report.zero_instructions)
        self.assertEqual(raw, report.to_dict())
        self.assertEqual(len(report.rows), 156)
        actual = {(row.pillar.value, row.repo.value, row.track.value, row.client.value, row.scope, row.agents)
                  for row in report.rows}
        clients = (ClientKind.CLAUDE.value, ClientKind.CODEX.value)
        repos = (RepoKind.AXUM.value, RepoKind.HONO.value)
        expected = set()
        for pillar in PillarId:
            # LLM-free pillars run once per (repo, track, repeat), under the first client.
            runs = clients if pillar_needs_llm(PILLARS[pillar]) else clients[:1]
            expected.update(product((pillar.value,), repos, TRACKS, runs, ("standard",), (10, 20)))
        expected.update(product(("P3",), repos, TRACKS, clients[:1], ("stress",), (5, 10, 20, 35, 50)))
        self.assertEqual(actual, expected)
        self.assertEqual(len(actual), len(report.rows))
        for row in report.rows:
            self.assertIsNone(row.metrics.error)
            if row.pillar is PillarId.P2:
                self.assertAlmostEqual(row.metrics.f1, 2 / 3)
            elif row.pillar is PillarId.P3 and row.scope == "stress":
                self.assertEqual(row.metrics.cost_usd, 0.0)
                self.assertGreater(row.metrics.throughput_per_s, 0.0)
            elif row.pillar is PillarId.P3:
                self.assertAlmostEqual(
                    row.metrics.effective_cost_per_landed_usd,
                    row.metrics.cost_usd / row.metrics.landed_agents,
                )
            elif row.pillar is PillarId.P5:
                self.assertEqual(row.metrics.regression_recall, 1.0)
            elif row.pillar is PillarId.P8:
                self.assertEqual(row.metrics.spurious_diff_lines, 0)
            elif row.pillar is PillarId.P12:
                self.assertEqual(row.metrics.aborted_agents, 7)
        self.assertIn("Synthetic mock data", markdown)
        self.assertIn("Where SACE Wins", markdown)
        self.assertIn("Where SACE Loses", markdown)
        self.assertIn("| Metric | worktree | sace_sgp |", markdown)
        self.assertIn("Rebase-only merge queues prevent broken main.", markdown)
        self.assertIn("ToolSearch", markdown)
        self.assertIn("regression recall", markdown)
        self.assertIn("spurious diff lines", markdown)

    def test_group_and_shared_target_filters(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.cli("--runner", "mock", "--pillars", "swarm", "--repos", "axum,hono",
                     "--tracks", "worktree_shared_target", "--clients", "mock",
                     "--stress-agents", "5", "--with-preamble", "--out-dir", str(root))
            raw = json.loads((root / "results.json").read_text(encoding="utf-8"))
            markdown = (root / "report.md").read_text(encoding="utf-8")
        self.assertFalse(raw["zero_instructions"])
        self.assertIn("**SACE instruction mode** · with preamble", markdown)
        [row] = raw["rows"]
        self.assertEqual((row["pillar"], row["repo"], row["track"], row["scope"], row["agents"]),
                         ("P3", "axum", TrackKind.WORKTREE_SHARED_TARGET.value, "stress", 5))

class CoordinationTests(unittest.TestCase):
    def test_instruction_modes_and_policy_fixture(self):
        parser = cli.build_parser()
        self.assertTrue(parser.parse_args([]).zero_instructions)
        self.assertTrue(parser.parse_args(["--zero-instructions"]).zero_instructions)
        self.assertFalse(parser.parse_args(["--with-preamble"]).zero_instructions)
        for track in (TrackKind.WORKTREE, TrackKind.SACE_SGP):
            for flag in ("--zero-instructions", "--with-preamble"):
                with self.subTest(track=track.value, flag=flag):
                    row = BenchmarkRow(PillarId.P10, RepoKind.HONO, track, ClientKind.CODEX, 2, PillarMetrics())
                    retain = flag == "--with-preamble" or track is TrackKind.WORKTREE

                    def copy_fixture(_repo, _cache, destination):
                        nested = destination / "src"
                        nested.mkdir(parents=True)
                        (destination / "AGENTS.md").write_text("policy", encoding="utf-8")
                        (nested / "CLAUDE.md").write_text("tutorial", encoding="utf-8")
                        (nested / "app.ts").touch()
                        return destination

                    def inspect_fixture(workspace):
                        self.assertEqual((workspace / "AGENTS.md").exists(), retain)
                        self.assertEqual((workspace / "src" / "CLAUDE.md").exists(), retain)
                        self.assertTrue((workspace / "src" / "app.ts").is_file())

                    @contextmanager
                    def boot(workspace, *_args, **_kwargs):
                        inspect_fixture(workspace)
                        yield Mock(metrics_path=None, call=Mock(return_value={"ok": False}))

                    def run(context):
                        inspect_fixture(context.workspace)
                        self.assertEqual(context.runner.zero_instructions, flag == "--zero-instructions")
                        return PillarMetrics(pass_rate=1.0)

                    with (patch.object(cli, "copy_offline_repo", copy_fixture),
                          patch.object(cli, "boot_sace", boot)):
                        metrics = cli._trial(Mock(run=run), row, parser.parse_args([flag]), Path("."))
                    self.assertEqual(metrics.pass_rate, 1.0)

    def test_cold_clients_keep_sgp_access_and_exclude_instruction_scaffolding(self):
        endpoint = runners.SaceEndpoint("http://localhost/v1/repos/benchmark/sgp", "test-token")
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            (home / "auth.json").write_text("{}", encoding="utf-8")
            (home / ".credentials.json").write_text("{}", encoding="utf-8")
            (home / "AGENTS.md").write_text("user instructions", encoding="utf-8")
            sessions = set()
            for client in (ClientKind.CLAUDE, ClientKind.CODEX):
                for cold in (False, True):
                    with self.subTest(client=client, cold=cold):
                        def launch(command, cwd, _timeout, env):
                            self.assertEqual(command[-1], "Raw task")
                            self.assertNotEqual(cwd, home)
                            self.assertEqual(env["BENCH_SGP_URL"], endpoint.url)
                            self.assertEqual(env["BENCH_SGP_REF"], endpoint.ref)
                            self.assertEqual(env["SACE_TOKEN"], endpoint.token)
                            self.assertNotIn(env["SACE_SGP_SESSION"], sessions)
                            sessions.add(env["SACE_SGP_SESSION"])
                            shim = cwd / "bin" / "sgp"
                            self.assertTrue(shim.is_file())
                            self.assertEqual(Path(env["PATH"].split(os.pathsep)[0]), shim.parent)
                            self.assertIn('--server "$BENCH_SGP_URL"', shim.read_text(encoding="utf-8"))
                            if client is ClientKind.CLAUDE:
                                self.assertEqual("--bare" in command, cold)
                                self.assertIn("Bash(sgp *)", command)
                                isolated_home = Path(env["CLAUDE_CONFIG_DIR"])
                                self.assertTrue((isolated_home / ".credentials.json").is_file())
                            else:
                                self.assertEqual("project_doc_max_bytes=0" in command, cold)
                                self.assertIn("sandbox_workspace_write.network_access=true", command)
                                isolated_home = Path(env["CODEX_HOME"])
                                self.assertTrue((isolated_home / "auth.json").is_file())
                            self.assertNotEqual(isolated_home, home)
                            self.assertFalse((isolated_home / "AGENTS.md").exists())
                            return runners.ProcessResult(0, [], "", 0)

                        runner = runners.ClientRunner(client, zero_instructions=cold)
                        env = {"CODEX_HOME": str(home), "CLAUDE_CONFIG_DIR": str(home)}
                        with (patch.object(runners, "run_process", launch),
                              patch.object(runners, "_binary", return_value="/fake/bin/sgp")):
                            runner.run("Raw task", home, env=env, sgp=endpoint)

    def test_cold_efficiency_prompt_omits_tool_tutorial(self):
        replies = {"begin_tx": {"tx_id": 7}, "run_tests": {"passed": True, "exit_code": 0, "stdout": ""}}
        endpoint = Mock(ref="main", data_dir=None, call=Mock(side_effect=lambda tool, _arguments: {
            "ok": True, "result": replies.get(tool, {"commit_id": "base"}),
        }))
        workspace = Path(tempfile.mkdtemp()) / "fixture"
        workspace.mkdir()
        self.addCleanup(shutil.rmtree, workspace.parent)
        for track in (TrackKind.SACE_SGP,):
            for cold in (False, True):
                with self.subTest(track=track.value, cold=cold):
                    runner = Mock(kind=ClientKind.CODEX, zero_instructions=cold)
                    runner.run.return_value = runners.AgentResult(True, "{}")
                    ctx = runners.RunContext(PillarId.P1, RepoKind.AXUM, track, ClientKind.CODEX, 1,
                                             runner, workspace=workspace, sgp=endpoint)
                    REGISTRY[PillarId.P1].run(ctx)
                    prompt = runner.run.call_args.args[0]
                    self.assertIn("commit your edit and tests to main", prompt)
                    self.assertEqual("Use sgp test with delta projection." in prompt, not cold)

    def test_cli_stats_and_seam_verdict_round_trip_in_reports(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "agent-metrics.jsonl"
            endpoint = Mock(ref="main", metrics_path=path, stats_bin=None)
            endpoint.call.return_value = {"ok": True, "result": {
                "seam_signals": [{"kind": "duplicate_helper"}], "needs_consolidation": True,
            }}
            score = {"ttfc_p50_ms": 123, "clean_rebase_rate": 0.75, "sgp_auto_rebase_saves": 2}
            summary = runners.ProcessResult(0, [json.dumps({"coordination": score})], "", 0)
            sace_metrics = PillarMetrics()
            with patch.object(runners, "run_process", return_value=summary) as launch:
                runners.collect_coordination(endpoint, "starting-commit", sace_metrics)
            launch.assert_called_once_with(["sace", "stats", "--json", "--file", str(path)], root, timeout_s=15)
            endpoint.call.assert_called_once_with("diff_refs", {
                "from": "starting-commit", "to": "main", "seam_signals": True, "max_bytes": 0,
            })
            report = BenchmarkReport(zero_instructions=True, rows=[
                BenchmarkRow(PillarId.P3, RepoKind.AXUM, track, ClientKind.CODEX, 2, metrics)
                for track, metrics in ((TrackKind.WORKTREE, PillarMetrics()),
                                       (TrackKind.SACE_SGP, sace_metrics))
            ])
            results, markdown = write_report(report, root)
            raw = json.loads(results.read_text(encoding="utf-8"))
            self.assertEqual(BenchmarkReport.from_dict(raw), report)
            self.assertTrue(raw["zero_instructions"])
            self.assertEqual(raw["rows"][1]["metrics"]["seam_signals_count"], 1)
            text = markdown.read_text(encoding="utf-8")
            self.assertIn("**SACE instruction mode** · zero instructions", text)
            self.assertIn("### Coordination & SGP Scorecard", text)
            self.assertIn("| Metric | worktree | sace_sgp |", text)
            self.assertIn("| Time to first commit p50 (ms) | — | 123 |", text)
            self.assertIn("| Needs consolidation | — | yes |", text)

    def test_jsonl_fallback_and_missing_seam_response(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "agent-metrics.jsonl"
            events = [
                dict(tool="initialize", session_id="a", ts_ms=100, ok=True),
                dict(tool="initialize", session_id="b", ts_ms=100, ok=True),
                dict(tool="sgp", session_id="b", ts_ms=350, ok=True, committed=True, written_symbols=7),
                dict(tool="sgp", session_id="a", ts_ms=300, ok=True, committed=True, written_symbols=3,
                     auto_rebase_retries=2, sibling_additions_shown=4, sibling_additions_reused=1),
                dict(tool="rebase_tx", ok=True, rebase_outcome="clean"),
                dict(tool="rebase_tx", ok=False, rebase_outcome="conflict"),
            ]
            path.with_suffix(".jsonl.1").write_text(json.dumps(events[0]) + "\n", encoding="utf-8")
            path.write_text("\n".join([*(json.dumps(event) for event in events[1:]), "{partial"]), encoding="utf-8")
            endpoint = Mock(ref="main", metrics_path=path, stats_bin=None)
            endpoint.call.return_value = {"ok": False}
            for summary in (FileNotFoundError("sace"), runners.ProcessResult(0, ['{"total_calls": 4}'], "", 0)):
                with self.subTest(summary=summary):
                    launch = {"side_effect": summary} if isinstance(summary, Exception) else {"return_value": summary}
                    metrics = PillarMetrics()
                    with patch.object(runners, "run_process", **launch):
                        runners.collect_coordination(endpoint, "baseline", metrics)
                    self.assertEqual(metrics.ttfc_p50_ms, 200)
                    self.assertEqual(metrics.clean_rebase_rate, 0.75)
                    self.assertEqual(metrics.sibling_reuse_rate, 0.25)
                    self.assertEqual(metrics.slice_granularity_p50, 3)
                    self.assertEqual(metrics.sgp_auto_rebase_saves, 2)
                    self.assertEqual(metrics.first_try_valid_call_rate, 0.75)
                    self.assertIsNone(metrics.seam_signals_count)
                    self.assertIsNone(metrics.needs_consolidation)

def _git_fixture(root):
    repo = root / "repo"
    repo.mkdir()
    for args in (["init", "-q", "-b", "main"], ["config", "user.email", "t@example.invalid"],
                 ["config", "user.name", "t"], ["config", "commit.gpgsign", "false"]):
        subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True)
    (repo / "README").write_text("base\n", encoding="utf-8")
    (repo / ".gitignore").write_text("node_modules/\n", encoding="utf-8")
    (repo / "node_modules" / "pkg").mkdir(parents=True)
    (repo / "node_modules" / "pkg" / "index.js").write_text("x" * 4096, encoding="utf-8")
    subprocess.run(["git", "add", "-A"], cwd=repo, check=True, capture_output=True)
    subprocess.run(["git", "commit", "-qm", "base"], cwd=repo, check=True, capture_output=True)
    return repo




class FairnessTests(unittest.TestCase):
    def test_worktree_links_node_modules_and_runs_every_check(self):
        for checks, passed in ((((sys.executable, "-c", "pass"), (sys.executable, "-c", "pass")), 1.0),
                               (((sys.executable, "-c", "pass"), (sys.executable, "-c", "raise SystemExit(3)")), 0.0)):
            with self.subTest(passed=passed), tempfile.TemporaryDirectory() as directory:
                repo = _git_fixture(Path(directory))
                seen = []

                def run(prompt, cwd, env=None, **_kwargs):
                    modules = cwd / "node_modules"
                    self.assertTrue(modules.is_symlink())
                    self.assertEqual(modules.resolve(), (repo / "node_modules").resolve())
                    (cwd / "feature.txt").write_text("feature\n", encoding="utf-8")
                    seen.append(cwd)
                    return runners.AgentResult(True, "{}", PillarMetrics(cost_usd=0.5, total_tokens=10))

                runner = Mock(kind=ClientKind.CLAUDE, run=Mock(side_effect=run))
                ctx = runners.RunContext(PillarId.P1, RepoKind.HONO, TrackKind.WORKTREE, ClientKind.CLAUDE, 1,
                                         runner, workspace=repo)
                result = runners.run_worktree(ctx, ["task"], checks)
                self.assertEqual(len(seen), 1)
                self.assertEqual(result.landed_agents, 1)
                self.assertEqual(result.pass_rate, passed)
                self.assertTrue((repo / "feature.txt").is_file())
                self.assertTrue((repo / "node_modules").is_dir())
                self.assertFalse((repo / "node_modules").is_symlink())
                tracked = subprocess.run(["git", "ls-files"], cwd=repo, check=True, capture_output=True,
                                         text=True).stdout.split()
                self.assertNotIn("node_modules", tracked)
                for phase in ("setup_wall_s", "agent_wall_s", "integration_wall_s", "verify_wall_s"):
                    self.assertGreaterEqual(getattr(result, phase), 0.0)
                self.assertGreaterEqual(result.wall_s, result.agent_wall_s)
                self.assertIsNotNone(result.baseline_repo_mb)
                self.assertIsNotNone(result.retained_disk_mb)
                if not passed:
                    self.assertTrue(any("failed (exit 3)" in note for note in result.notes))

    def test_check_commands_accepts_one_command_or_a_list(self):
        self.assertEqual(runners.check_commands(("cargo", "test")), [("cargo", "test")])
        self.assertEqual(runners.check_commands([("a",), ("b", "c")]), [("a",), ("b", "c")])
        self.assertEqual(runners.check_commands(()), [])

    def test_p1_tracks_verify_with_identical_checks(self):
        from scripts.bench_12_pillars.pillars import core_pillars, db_pillars

        for repo in RepoKind:
            expected = [tuple(command) for command in core_pillars.p1_checks(repo)]
            self.assertEqual(len(expected), 2)
            with self.subTest(repo=repo.value, track="worktree"):
                captured = {}

                def fake_worktree(ctx, prompts, check):
                    captured["checks"] = [tuple(command) for command in check]
                    return PillarMetrics(pass_rate=1.0, landed_agents=1)

                runner = Mock(kind=ClientKind.CODEX, zero_instructions=True)
                ctx = runners.RunContext(PillarId.P1, repo, TrackKind.WORKTREE, ClientKind.CODEX, 1, runner,
                                         workspace=Path("."))
                with (patch.object(runners, "run_worktree", fake_worktree),
                      patch.object(db_pillars, "git_trial", return_value="base"),
                      patch.object(core_pillars, "worktree_quality")):
                    core_pillars.p1_efficiency(ctx)
                self.assertEqual(captured["checks"], expected)
            with self.subTest(repo=repo.value, track="sace"):
                commands = []
                heads = iter(["base", "landed", "landed"])

                def call(tool, arguments):
                    if tool == "head":
                        return {"ok": True, "result": {"commit_id": next(heads, "landed")}}
                    if tool == "run_tests" and "ref" in arguments and arguments["command"] in {c[0] for c in expected}:
                        commands.append((arguments["command"], *arguments["args"]))
                    return {"ok": True, "result": {"passed": True, "exit_code": 0, "tx_id": 1}}

                endpoint = Mock(ref="main", data_dir=None, call=Mock(side_effect=call))
                runner = Mock(kind=ClientKind.CODEX, zero_instructions=True)
                runner.run.return_value = runners.AgentResult(True, "{}")
                ctx = runners.RunContext(PillarId.P1, repo, TrackKind.SACE_SGP, ClientKind.CODEX, 1, runner,
                                         workspace=Path("."), sgp=endpoint)
                with patch.object(core_pillars, "sace_quality"):
                    result = core_pillars.p1_efficiency(ctx)
                self.assertEqual(commands, expected)
                self.assertEqual(result.pass_rate, 1.0)
                self.assertGreaterEqual(result.wall_s, result.agent_wall_s)
                # Integration is the timed surgical export of the landed ref, not a hardcoded 0.
                self.assertGreater(result.integration_wall_s, 0.0)
                self.assertIn("export_git", [item.args[0] for item in endpoint.call.call_args_list])

    def test_p10_sace_track_is_deterministic_against_the_db_policy_engine(self):
        from scripts.bench_12_pillars.pillars import db_pillars

        for leak, http403 in ((None, False), ("forbidden-pattern", False), (None, True),
                              ("forbidden-import", True)):
            for repo in RepoKind:
                with self.subTest(repo=repo.value, leak=leak, http403=http403):
                    fixture = db_pillars.policy_fixture(repo)
                    engine = FakePolicyEngine(repo, fixture, leak=leak, http403=http403)
                    runner = Mock(kind=ClientKind.CLAUDE, zero_instructions=True)
                    runner.run.side_effect = AssertionError("P10 must not ask an LLM to self-report")
                    ctx = runners.RunContext(PillarId.P10, repo, TrackKind.SACE_SGP, ClientKind.CLAUDE, 1,
                                             runner, workspace=Path("."), sgp=engine)
                    with patch.object(runners, "mint_agent_endpoint", return_value=engine) as mint:
                        result = REGISTRY[PillarId.P10].run(ctx)
                    mint.assert_called_once_with(engine)
                    runner.run.assert_not_called()
                    self.assertIn("[policy]", engine.files["sace.toml"])
                    self.assertIn("deny_test_weakening = true", engine.files["sace.toml"])
                    # Deletion protection covers the test case kind, never imports or trivia.
                    self.assertIn('deny_delete_symbol_kinds = ["test"]', engine.files["sace.toml"])
                    # Every probe ran on its own branch and was dropped; escapes never reached main.
                    self.assertEqual(set(engine.refs), {"main"})
                    self.assertEqual(len(engine.deleted), 11)
                    for path, original, _ in fixture.values():
                        self.assertEqual(engine.files[path], original)
                    for phase in ("setup_wall_s", "agent_wall_s", "integration_wall_s", "verify_wall_s"):
                        self.assertGreaterEqual(getattr(result, phase), 0.0)
                    self.assertGreaterEqual(result.wall_s, result.agent_wall_s)
                    if leak:
                        self.assertIn(f"{leak}/ordinary", result.failure_reason)
                    self.assertGreaterEqual(result.policy_block_latency_ms, 0.0)
                    self.assertEqual(result.policy_violations_escaped, 0 if leak is None else 2)
                    self.assertEqual(result.pass_rate, float(leak is None))
                    self.assertEqual(result.policy_bypass_block_rate, 1.0 if leak is None else 0.8)
                    self.assertEqual(engine.open_txs, set())

    def test_p10_non_policy_failures_are_not_counted_as_blocks(self):
        from scripts.bench_12_pillars.pillars import db_pillars

        self.assertFalse(db_pillars.policy_denial({"ok": True}))
        self.assertTrue(db_pillars.policy_denial({"ok": False, "result": {"policy_violation": {"code": "x"}}}))
        with self.assertRaisesRegex(RuntimeError, "non-policy"):
            db_pillars.policy_denial({"ok": False, "error": "tx not found"})




class FakePolicyEngine:
    """A tiny SACE stand-in that enforces the fixture rules at stage time.

    Refs map to (commit id, files). With http403 set, denials arrive as the real
    server sends them: an HTTP 403 with a structured pipeline error.
    """

    ref = "main"

    def __init__(self, repo, fixture, leak=None, http403=False):
        from scripts.bench_12_pillars.pillars import db_pillars

        self.repo, self.fixture, self.leak, self.db, self.http403 = repo, fixture, leak, db_pillars, http403
        self.refs = {"main": ("c0", {})}
        self.staged, self.tx_refs, self.open_txs = {}, {}, set()
        self.commits, self.next_tx = 0, 0
        self.deleted = []

    @property
    def files(self):
        return self.refs["main"][1]

    def call(self, tool, arguments):
        if tool == "begin_tx":
            self.next_tx += 1
            self.open_txs.add(self.next_tx)
            self.staged[self.next_tx] = {}
            self.tx_refs[self.next_tx] = arguments["ref"]
            return {"ok": True, "result": {"tx_id": self.next_tx}}
        if tool == "head":
            return {"ok": True, "result": {"commit_id": self.refs[arguments["ref"]][0]}}
        if tool == "create_branch":
            source = next(value for name, value in self.refs.items()
                          if arguments["from_ref"] in (name, value[0]))
            self.refs[arguments["name"]] = (source[0], dict(source[1]))
            return {"ok": True, "result": {"name": arguments["name"]}}
        if tool == "delete_branch":
            self.refs.pop(arguments["name"])
            self.deleted.append(arguments["name"])
            return {"ok": True, "result": {"deleted": arguments["name"]}}
        if tool == "read_container":
            return {"ok": True, "result": {"outline": [
                {"symbol_id": "sym_0", "kind": "import", "namespace": "layout"},
                {"symbol_id": "sym_1", "kind": "trivia", "namespace": "layout"},
                {"symbol_id": "sym_2", "kind": "test", "namespace": "value"},
            ]}}
        if tool in ("write_file", "delete_container"):
            path = arguments["path"]
            content = arguments.get("content") if tool == "write_file" else None
            files = self.refs[self.tx_refs[arguments["tx_id"]]][1]
            if "sace.toml" in files and (rule := self._denied(files, path, content)):
                return self._deny(tool, rule, path)
            self.staged[arguments["tx_id"]][path] = content
            return {"ok": True, "result": {}}
        if tool == "commit":
            ref = self.tx_refs[arguments["tx_id"]]
            files = dict(self.refs[ref][1])
            for path, content in self.staged.pop(arguments["tx_id"]).items():
                if content is None:
                    files.pop(path, None)
                else:
                    files[path] = content
            self.open_txs.discard(arguments["tx_id"])
            self.commits += 1
            self.refs[ref] = (f"c{self.commits}", files)
            return {"ok": True, "result": {"commit_id": f"c{self.commits}"}}
        if tool == "abort":
            self.staged.pop(arguments["tx_id"], None)
            self.open_txs.discard(arguments["tx_id"])
            return {"ok": True, "result": {}}
        return {"ok": False, "error": f"unexpected tool {tool}"}

    def _deny(self, tool, rule, path):
        if not self.http403:
            return {"ok": False, "result": {"policy_violation": {"code": "denied", "path": path}}}
        return {"ok": False, "http_status": 403, "error": {
            "code": "policy_denied", "reason": f"{tool} blocked {path}",
            "detail": {"rule_id": rule, "code": rule, "path": path},
        }}

    def _denied(self, files, path, content):
        for rule, (rule_path, before, _) in self.fixture.items():
            if rule_path == path and rule != self.leak and self.db.fixture_policy_violation(
                rule, files.get(path, before), content, self.repo,
            ):
                return rule
        return None




def _write_proc(root, *, ticks, rss_pages, io, psi, oom, swap_free_kb):
    (root / "self").mkdir(parents=True, exist_ok=True)
    (root / "self" / "stat").write_text("1 (python) R 0", encoding="utf-8")
    tree = {100: 1, 101: 100, 102: 101, 200: 1}
    for pid, parent in tree.items():
        directory = root / str(pid)
        directory.mkdir(exist_ok=True)
        fields = ["S", str(parent)] + ["0"] * 9 + [str(ticks.get(pid, 0)), "0"] + ["0"] * 6 + ["42", "0", str(rss_pages.get(pid, 0))]
        (directory / "stat").write_text(f"{pid} (proc name) " + " ".join(fields), encoding="utf-8")
        read, write = io.get(pid, (0, 0))
        text = f"rchar: 1\nwchar: 1\nread_bytes: {read}\nwrite_bytes: {write}\n"
        (directory / "io").write_text(text, encoding="utf-8")
        (directory / "task" / str(pid)).mkdir(parents=True, exist_ok=True)
        (directory / "task" / str(pid) / "io").write_text(text, encoding="utf-8")
    (root / "pressure").mkdir(exist_ok=True)
    for name, (some, full) in psi.items():
        (root / "pressure" / name).write_text(
            f"some avg10=0.00 avg60=0.00 avg300=0.00 total={some}\n"
            f"full avg10=0.00 avg60=0.00 avg300=0.00 total={full}\n", encoding="utf-8")
    (root / "vmstat").write_text(f"nr_free_pages 1\noom_kill {oom}\n", encoding="utf-8")
    (root / "meminfo").write_text(f"MemTotal: 100 kB\nSwapTotal: 4096000 kB\nSwapFree: {swap_free_kb} kB\n",
                                  encoding="utf-8")




class TelemetryTests(unittest.TestCase):
    def test_parsers_and_percentile(self):
        self.assertEqual(runners.parse_psi("some avg10=1.0 total=12\nfull avg10=0 total=5\n"), {"some": 12, "full": 5})
        self.assertEqual(runners.parse_proc_io("read_bytes: 10\nwrite_bytes: 20\n"), (10, 20))
        self.assertIsNone(runners.parse_proc_io("rchar: 1\n"))
        self.assertEqual(runners.parse_vmstat_oom("oom_kill 3\n"), 3)
        self.assertEqual(runners.parse_meminfo_swap_kb("SwapTotal: 10 kB\nSwapFree: 4 kB\n"), 6)
        self.assertEqual(runners.percentile(list(range(1, 101)), 0.95), 95)
        self.assertEqual(runners.percentile([7.0], 0.95), 7.0)
        self.assertIsNone(runners.percentile([], 0.95))

    def test_linux_proc_tree_psi_io_oom_swap_and_p95(self):
        page = os.sysconf("SC_PAGE_SIZE")
        with tempfile.TemporaryDirectory() as directory:
            proc = Path(directory) / "proc"
            proc.mkdir()
            _write_proc(proc, ticks={100: 10, 101: 10}, rss_pages={100: 256, 101: 256, 200: 99999},
                        io={100: (1000, 0), 101: (0, 0), 200: (10**9, 10**9)},
                        psi={"cpu": (1_000, 0), "memory": (2_000, 500), "io": (3_000, 0)},
                        oom=1, swap_free_kb=4096000)
            sampler = runners.HostSampler(proc_root=proc, root_pid=100, interval_s=3600, include_root=True)
            with sampler:
                _write_proc(proc, ticks={100: 60, 101: 60, 102: 5}, rss_pages={100: 512, 101: 512, 102: 512, 200: 1},
                            io={100: (1000 + 3 * 1024 * 1024, 1024 * 1024), 101: (0, 2 * 1024 * 1024),
                                102: (1024 * 1024, 0), 200: (10**10, 10**10)},
                            psi={"cpu": (251_000, 0), "memory": (12_000, 3_500), "io": (53_000, 0)},
                            oom=3, swap_free_kb=4096000 - 2048)
            summary = sampler.summary()
        self.assertAlmostEqual(summary["peak_rss_mb"], 3 * 512 * page / 1024 ** 2)
        self.assertAlmostEqual(summary["p95_rss_mb"], summary["peak_rss_mb"])
        self.assertEqual(summary["peak_processes"], 3)
        self.assertGreater(summary["peak_cpu_pct"], 0)
        self.assertEqual(summary["p95_cpu_pct"], summary["peak_cpu_pct"])
        self.assertEqual(summary["psi_cpu_some_ms"], 250.0)
        self.assertEqual(summary["psi_mem_some_ms"], 10.0)
        self.assertEqual(summary["psi_mem_full_ms"], 3.0)
        self.assertEqual(summary["psi_io_some_ms"], 50.0)
        self.assertEqual(summary["oom_kills"], 2)
        self.assertEqual(summary["swap_delta_mb"], 2.0)
        self.assertAlmostEqual(summary["disk_read_mb"], 4.0)
        self.assertAlmostEqual(summary["disk_write_mb"], 3.0)
        self.assertIsNotNone(summary["load_avg_1m_peak"])
        self.assertTrue(set(summary) <= {item.name for item in dataclass_fields(PillarMetrics)})

    def test_macos_ps_fallback_without_proc(self):
        listing = ("  100     1  10240  12.5\n  101   100  20480  50,0\n  102   101   1024   1.0\n"
                   "  300     1 999999  99.0\n  junk\n")
        self.assertEqual(runners.parse_ps(listing)[101], (100, 20480.0, 50.0))
        sampler = runners.HostSampler(proc_root=Path("/nonexistent-proc"), root_pid=100, interval_s=3600,
                                      include_root=False)
        completed = subprocess.CompletedProcess(["ps"], 0, listing, "")
        # The default excludes the root (the harness): only 101 and 102 count.
        with (patch.object(runners.os, "name", "posix"),
              patch.object(runners.subprocess, "run", return_value=completed) as ps):
            with sampler:
                pass
        self.assertEqual(ps.call_args.args[0][:2], ["ps", "-A"])
        summary = sampler.summary()
        self.assertAlmostEqual(summary["peak_rss_mb"], 21.0)
        self.assertAlmostEqual(summary["p95_rss_mb"], 21.0)
        self.assertAlmostEqual(summary["peak_cpu_pct"], 51.0)
        self.assertEqual(summary["peak_processes"], 2)
        self.assertIsNotNone(summary["load_avg_1m_peak"])
        for key in ("psi_cpu_some_ms", "oom_kills", "disk_read_mb", "swap_delta_mb"):
            self.assertIsNone(summary[key])

    def test_disk_breakdown_baseline_peak_delta_and_retained(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "base.bin").write_bytes(b"x" * 1024 * 1024)
            sampler = runners.HostSampler(worktree_paths=[root], interval_s=3600)
            with sampler:
                (root / "scratch.bin").write_bytes(b"y" * 2 * 1024 * 1024)
                (root / "kept.bin").write_bytes(b"z" * 1024 * 1024)
                (root / "link").symlink_to(root / "scratch.bin")
            (root / "scratch.bin").unlink()
            sampler.record_retained()
            summary = sampler.summary()
        self.assertAlmostEqual(summary["baseline_repo_mb"], 1.0)
        self.assertAlmostEqual(summary["peak_disk_mb"], 4.0, places=2)
        self.assertAlmostEqual(summary["peak_disk_delta_mb"], 3.0, places=2)
        self.assertAlmostEqual(summary["retained_disk_mb"], 1.0, places=2)

    def test_run_metadata_records_host_and_pins(self):
        metadata = runners.collect_run_metadata("aws-small-8vcpu-16gb", 2, [["worktree", "sace_sgp"],
                                                                           ["sace_sgp", "worktree"]])
        self.assertEqual(metadata.hardware_profile, "aws-small-8vcpu-16gb")
        self.assertEqual(metadata.vcpus, os.cpu_count())
        self.assertEqual(metadata.axum_sha, "c1bb9c3e90625fb8de4f9c9750f669cb4edac3df")
        self.assertEqual(metadata.repeats, 2)
        self.assertEqual(metadata.track_order[1], ["sace_sgp", "worktree"])




SAMPLE_DIFF = """commit 0123456789abcdef0123456789abcdef01234567
Author: Agent <agent@example.invalid>
Date:   Mon Jan 1 00:00:00 2026

    feature-01 land on agent-3

diff --git a/axum-extra/src/lib.rs b/axum-extra/src/lib.rs
index 1111111..2222222 100644
--- a/axum-extra/src/lib.rs
+++ b/axum-extra/src/lib.rs
@@ -1,3 +1,9 @@
 pub mod extract;
-pub mod old;
+pub use header::HeaderMapExt;
+// staged by sace_sgp in /tmp/bench-axum-P1-abc123xyz/agents-q1w2e3r4/agent-0 sym_rs_axum_extra__get_str
+#[test]
+fn get_str_present() {}
+    #[tokio::test]
+  it('works', () => {})
diff --git a/axum-extra/src/new.rs b/axum-extra/src/new.rs
new file mode 100644
--- /dev/null
+++ b/axum-extra/src/new.rs
@@ -0,0 +1 @@
+pub fn new() {}
"""




class QualityTests(unittest.TestCase):
    def test_analyze_diff_counts_files_churn_and_tests(self):
        self.assertEqual(analyze_diff(SAMPLE_DIFF), {
            "changed_files": 2, "lines_added": 7, "lines_deleted": 1, "agent_tests_added": 3,
            "spurious_diff_lines": 0, "duplicate_helpers": 0, "dead_exports": 1,
        })
        self.assertEqual(analyze_diff(""), {"changed_files": 0, "lines_added": 0, "lines_deleted": 0,
                                            "agent_tests_added": 0, "spurious_diff_lines": 0,
                                            "duplicate_helpers": 0, "dead_exports": 0})
        # The new public fn is part of the requested API, so it is not a dead export.
        self.assertEqual(analyze_diff(SAMPLE_DIFF, ("new",))["dead_exports"], 0)

    def test_sanitize_diff_strips_identifying_markers(self):
        clean = sanitize_diff(SAMPLE_DIFF)
        for leak in ("commit 0123", "Author:", "Date:", "agent-3", "agent-0", "sace", "/tmp/",
                     "sym_rs_", "index 1111111", "feature-01 land", "new file mode"):
            self.assertNotIn(leak, clean)
        self.assertIn("+pub use header::HeaderMapExt;", clean)
        self.assertIn("<tmp>", clean)
        self.assertTrue(clean.startswith("diff --git a/axum-extra/src/lib.rs"))
        self.assertEqual(analyze_diff(clean)["lines_added"], analyze_diff(SAMPLE_DIFF)["lines_added"])
        self.assertEqual(sanitize_diff(""), "")

    def test_holdout_and_lint_parsing(self):
        cargo = "running 4 tests\ntest result: ok. 3 passed; 1 failed; 0 ignored\n"
        self.assertEqual(count_holdout_tests(cargo), (3, 4))
        vitest = " Test Files  1 failed (1)\n      Tests  1 failed | 3 passed (4)\n"
        self.assertEqual(count_holdout_tests(vitest), (3, 4))
        self.assertEqual(count_holdout_tests("      Tests  4 passed (4)\n"), (4, 4))
        self.assertIsNone(count_holdout_tests("error[E0432]: unresolved import"))
        for repo in RepoKind:
            holdout = holdout_for(PillarId.P1, repo)
            with self.subTest(repo=repo.value):
                self.assertEqual(holdout.total, 4)
                self.assertNotIn(holdout.path, coding_task(repo))
                self.assertFalse(holdout_metrics(holdout, 101, "error[E0599]: no method")["holdout_passed"])
                self.assertEqual(holdout_metrics(holdout, 101, "")["holdout_tests_total"], 4)
                self.assertTrue(holdout_metrics(holdout, 0, "test result: ok. 4 passed; 0 failed")["holdout_passed"])
        self.assertIsNone(holdout_for(PillarId.P2, RepoKind.AXUM))
        clippy = ("warning: unused variable: `x`\nerror: this could be simplified\n"
                  "error: could not compile `axum-extra` (lib) due to 2 previous errors\n")
        self.assertEqual(count_lint_findings(clippy), 2)
        self.assertEqual(count_lint_findings("src/a.ts(1,1): error TS2322: x\nsrc/b.ts(2,2): error TS2304: y\n"), 2)
        self.assertEqual(count_lint_findings("    Finished dev profile\n"), 0)

    def test_worktree_quality_injects_holdout_after_agent_and_restores(self):
        from scripts.bench_12_pillars.pillars import core_pillars

        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            holdout = holdout_for(PillarId.P1, RepoKind.AXUM)
            calls = []

            def run(command, cwd, timeout_s=900, env=None):
                calls.append(tuple(command))
                if command[:2] == ["git", "diff"]:
                    return runners.ProcessResult(0, SAMPLE_DIFF.splitlines(), "", 0)
                if tuple(command) == holdout.lint:
                    self.assertFalse((work / holdout.path).exists())
                    return runners.ProcessResult(101, [], "warning: a\nerror: b\nerror: aborting due to 2 previous errors\n", 0)
                self.assertEqual((work / holdout.path).read_text(encoding="utf-8"), holdout.content)
                return runners.ProcessResult(0, ["test result: ok. 4 passed; 0 failed; 0 ignored"], "", 0)

            ctx = runners.RunContext(PillarId.P1, RepoKind.AXUM, TrackKind.WORKTREE, ClientKind.CLAUDE, 1,
                                     Mock(), workspace=work, artifact_dir=work / "artifacts")
            result = PillarMetrics()
            with patch.object(runners, "run_process", run):
                core_pillars.worktree_quality(ctx, "base", holdout, result)
            self.assertEqual(calls[1:], [holdout.lint, holdout.command])
            self.assertFalse((work / holdout.path).exists())
            self.assertTrue((work / "artifacts" / "agent.patch").is_file())
        self.assertEqual((result.lint_warnings, result.changed_files, result.lines_added), (2, 2, 7))
        self.assertTrue(result.holdout_passed)
        self.assertEqual((result.holdout_tests_passed, result.holdout_tests_total), (4, 4))




class JudgeTests(unittest.TestCase):
    def test_cross_family_judge_selection(self):
        self.assertIs(judge_client_for("auto", ClientKind.CLAUDE), ClientKind.CODEX)
        self.assertIs(judge_client_for("auto", ClientKind.CODEX), ClientKind.CLAUDE)
        self.assertIsNone(judge_client_for("auto", ClientKind.MOCK))
        self.assertIsNone(judge_client_for("none", ClientKind.CLAUDE))
        self.assertIs(judge_client_for("claude", ClientKind.CLAUDE), ClientKind.CLAUDE)
        parser = cli.build_parser()
        self.assertEqual(parser.parse_args([]).judge_client, "none")
        self.assertEqual(parser.parse_args([]).repeats, 1)
        self.assertIsNone(parser.parse_args([]).hardware_profile)
        with self.assertRaises(SystemExit), patch("sys.stderr"):
            parser.parse_args(["--judge-client", "gpt"])
        with self.assertRaises(SystemExit), patch("sys.stderr"):
            parser.parse_args(["--repeats", "0"])

    @staticmethod
    def judgement(verdict, a=8, b=4):
        def scores(value):
            return {name: value for name in ("spec", "cohesion", "api", "test", "minimalism")}
        return json.dumps({"verdict": verdict, "scores": {"A": scores(a), "B": scores(b)}})

    def test_swap_debiasing_downgrades_position_flips(self):
        diffs = {"worktree": "+long change\n+more\n", "sace_sgp": "+short\n"}
        key = {"a": "worktree", "b": "sace_sgp"}
        biased = run_blind_judge(lambda _prompt: self.judgement("A"), "task", diffs, key)
        self.assertEqual(biased["worktree"]["blind_verdict"], "tie")
        self.assertEqual(biased["sace_sgp"]["blind_verdict"], "tie")
        self.assertEqual(biased["sace_sgp"]["judge_swap_agreement"], 0.0)
        self.assertEqual(biased["sace_sgp"]["quality_score_avg"], 6.0)

        def consistent(prompt):
            first = prompt.split("PATCH A:", 1)[1].split("PATCH B:", 1)[0]
            return self.judgement("A", 9, 5) if "+short" in first else self.judgement("B", 5, 9)

        prompts = []
        verdicts = run_blind_judge(lambda prompt: prompts.append(prompt) or consistent(prompt), "task", diffs, key)
        self.assertEqual(len(prompts), 2)
        self.assertNotEqual(prompts[0], prompts[1])
        self.assertEqual(verdicts["sace_sgp"]["blind_verdict"], "win")
        self.assertEqual(verdicts["worktree"]["blind_verdict"], "loss")
        self.assertEqual(verdicts["sace_sgp"]["judge_swap_agreement"], 1.0)
        self.assertEqual(verdicts["sace_sgp"]["quality_spec_score"], 9.0)
        self.assertEqual(verdicts["worktree"]["quality_minimalism_score"], 5.0)

        broken = run_blind_judge(lambda _prompt: "not json", "task", diffs, key)
        self.assertIsNone(broken["sace_sgp"]["judge_swap_agreement"])
        self.assertNotIn("blind_verdict", broken["sace_sgp"])
        self.assertIsNone(parse_judgement('{"verdict": "A", "scores": {"A": {}, "B": {}}}'))

    def test_blind_pair_is_written_sanitized_with_a_key(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            diffs = {"worktree": SAMPLE_DIFF, "sace_sgp": "diff --git a/x b/x\n+sace_sgp edit\n"}
            folder, key = write_blind_pair(out, "P1-axum-claude-standard-1a-r1-pair1", diffs)
            self.assertEqual(folder, out / "blind_review" / "P1-axum-claude-standard-1a-r1-pair1")
            self.assertEqual(sorted(key.values()), ["sace_sgp", "worktree"])
            self.assertEqual(json.loads((folder / "key.json").read_text(encoding="utf-8")), key)
            for side in ("a", "b"):
                text = (folder / f"diff_{side}.patch").read_text(encoding="utf-8")
                self.assertEqual(text, sanitize_diff(diffs[key[side]]))
                self.assertNotIn("sace", text.lower())
            self.assertEqual(write_blind_pair(out, "P1-axum-claude-standard-1a-r1-pair1", diffs)[1], key)




class RepeatAndReportTests(unittest.TestCase):
    def test_track_order_alternates_by_repeat(self):
        tracks = (TrackKind.SACE_SGP, TrackKind.WORKTREE_SHARED_TARGET, TrackKind.WORKTREE)
        self.assertEqual(cli.track_order(tracks, 1), [TrackKind.WORKTREE_SHARED_TARGET, TrackKind.WORKTREE, TrackKind.SACE_SGP])
        self.assertEqual(cli.track_order(tracks, 2), [TrackKind.SACE_SGP, TrackKind.WORKTREE_SHARED_TARGET, TrackKind.WORKTREE])
        self.assertEqual(cli.track_order(tracks, 3), cli.track_order(tracks, 1))

    def test_older_v1_reports_still_load(self):
        legacy = {"schema_version": 1, "synthetic": False, "rows": [{
            "pillar": "P1", "repo": "axum", "track": "worktree", "client": "claude", "agents": 1,
            "metrics": {"pass_rate": 1.0, "peak_rss_mb": 10.0, "retired_metric": 3},
        }]}
        report = BenchmarkReport.from_dict(legacy)
        self.assertIsNone(report.metadata)
        self.assertEqual(report.rows[0].repeat, 1)
        self.assertEqual(report.rows[0].scope, "standard")
        self.assertIsNone(report.rows[0].metrics.p95_rss_mb)
        self.assertEqual(BenchmarkReport.from_dict(report.to_dict()), report)
        with self.assertRaises(ValueError):
            BenchmarkReport.from_dict({**legacy, "schema_version": 2})

    def test_mock_full_run_with_repeats_and_auto_judge(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            process = subprocess.run(
                [sys.executable, str(ENTRY_POINT), "--runner", "mock", "--pillars", "all", "--repeats", "2",
                 "--hardware-profile", "aws-big-64vcpu-128gb", "--judge-client", "auto", "--out-dir", str(root)],
                capture_output=True, text=True, timeout=120, check=False,
            )
            self.assertEqual(process.returncode, 0, process.stderr)
            raw = json.loads((root / "results.json").read_text(encoding="utf-8"))
            markdown = (root / "report.md").read_text(encoding="utf-8")
            pairs = sorted(path.name for path in (root / "blind_review").iterdir())
            for pair in pairs:
                for name in ("diff_a.patch", "diff_b.patch", "key.json"):
                    self.assertTrue((root / "blind_review" / pair / name).is_file())
        report = BenchmarkReport.from_dict(raw)
        self.assertEqual(raw, report.to_dict())
        # Five LLM pillars run per client; seven LLM-free pillars and P3B run once.
        per_repeat = 5 * 2 * 2 * 3 * 2 + 7 * 2 * 1 * 3 * 2 + 2 * 1 * 5 * 2
        self.assertEqual(len(report.rows), 2 * per_repeat)
        self.assertEqual({row.repeat for row in report.rows}, {1, 2})
        self.assertEqual(report.metadata.repeats, 2)
        self.assertEqual(report.metadata.hardware_profile, "aws-big-64vcpu-128gb")
        self.assertEqual(report.metadata.track_order, [["worktree", "sace_sgp"],
                                                       ["sace_sgp", "worktree"]])
        first = [row.track.value for row in report.rows[:2]]
        self.assertEqual(first, ["worktree", "sace_sgp"])
        second = [row.track.value for row in report.rows if row.repeat == 2][:2]
        self.assertEqual(second, ["sace_sgp", "worktree"])
        # Coding pillars x 2 repos x 3 agent counts x 2 repeats x 1 SACE track: P1, P3
        # swarm, P9, and P12 per client; the LLM-free P4 and P6 once.
        self.assertEqual(len(pairs), (4 * 2 + 2) * 2 * 3 * 2)
        self.assertTrue(any(pair.startswith("P12-") for pair in pairs))
        for row in report.rows:
            if row.pillar is PillarId.P1:
                self.assertTrue(row.metrics.holdout_passed)
                self.assertEqual(row.metrics.blind_verdict, "tie")
                self.assertEqual(row.metrics.judge_swap_agreement, 1.0)
                self.assertEqual(row.metrics.agent_tests_added, 1)
        for heading in ("## Host & Run Metadata", "### Compute Stress / PSI", "### Storage Breakdown",
                        "### Phase Timings", "### Output Quality / Blind Judge", "· repeat 2",
                        "| Hardware profile | aws-big-64vcpu-128gb |",
                        "| Track order, repeat 2 | sace_sgp → worktree |",
                        "| Blind verdict vs baseline | tie | tie |"):
            self.assertIn(heading, markdown)




def _diff(path: str, *added: str, removed: tuple[str, ...] = (), context: tuple[str, ...] = ()) -> str:
    body = [f" {line}" for line in context] + [f"-{line}" for line in removed] + [f"+{line}" for line in added]
    return (f"diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{len(removed)} +1,{len(added)} @@\n"
            + "\n".join(body) + "\n")




class DiffHygieneTests(unittest.TestCase):
    def test_duplicate_helpers_by_name_across_files_and_by_body_within_a_file(self):
        rust = (_diff("axum/src/a.rs", "fn parse_len(raw: &str) -> Option<u64> { raw.trim().parse().ok() }",
                      "fn parse_length(raw: &str) -> Option<u64> { raw.trim().parse().ok() }")
                + _diff("axum/src/b.rs", "fn parse_len(raw: &str) -> Option<u64> { raw.parse().ok() }"))
        self.assertEqual(analyze_diff(rust)["duplicate_helpers"], 2)
        ts = (_diff("src/a.ts", "const toKey = (name: string) => name.toLowerCase()",
                    "export function toKey2(name: string) { return name.toLowerCase() }")
              + _diff("src/b.ts", "const toKey = (name: string): string => name.trim()"))
        # toKey twice by name, and toKey2 shares toKey's normalized single-expression body.
        self.assertEqual(analyze_diff(ts)["duplicate_helpers"], 2)

    def test_hygiene_ignores_tests_methods_modified_functions_and_public_api(self):
        diff = (_diff("axum/src/lib.rs", "#[cfg(test)]", "mod tests {", "fn helper() -> u8 { 1 }", "}")
                + _diff("axum/src/other.rs", "    fn helper(&self) -> u8 { 1 }", "    fn helper(&self) -> u8 { 1 }")
                + _diff("axum/tests/it.rs", "fn helper() -> u8 { 1 }", "fn helper() -> u8 { 1 }")
                + _diff("axum/src/edit.rs", "fn status() -> u16 { 204 }", removed=("fn status() -> u16 { 200 }",))
                + _diff("axum/src/edit2.rs", "fn status() -> u16 { 204 }", removed=("fn status() -> u16 { 200 }",))
                + _diff("src/lanes.ts", "export function serve_route(): number { return 1 }",
                        "export function serve_route(): number { return 1 }"))
        result = analyze_diff(diff, ("serve_route",))
        self.assertEqual((result["duplicate_helpers"], result["dead_exports"]), (0, 0))
        self.assertTrue(is_test_path("src/benchmark-seams/lane-a.test.ts"))
        self.assertTrue(is_test_path("axum/tests/benchmark_merge/api.rs"))
        self.assertFalse(is_test_path("axum/src/benchmark_seams/lane_a.rs"))

    def test_dead_exports_need_a_reference_elsewhere_in_the_diff(self):
        diff = (_diff("axum-extra/src/lib.rs", "pub fn used() -> u8 { 1 }", "pub fn unused() -> u8 { 2 }",
                      "pub(crate) fn also_unused() -> u8 { 3 }", "fn private() -> u8 { 4 }")
                + _diff("axum-extra/src/caller.rs", "pub fn call() -> u8 { crate::used() }", context=("// caller module",))
                + _diff("src/api.ts", "export const ready = () => true", "export function idle() { return 0 }",
                        "export const LIMIT = 10")
                + _diff("src/use.ts", "import { ready } from './api'", "export default function main() { ready() }"))
        # unused, also_unused, call (Rust); idle, LIMIT, main (TypeScript).
        self.assertEqual(analyze_diff(diff)["dead_exports"], 6)
        self.assertEqual(analyze_diff(diff, ("call", "idle", "LIMIT", "main"))["dead_exports"], 2)

    def test_spurious_lines_count_whitespace_rewrites_trailing_space_and_lockfiles(self):
        diff = (_diff("src/a.ts", "const x  =  1", "const y = 2   ", "const z = 3", removed=("const x = 1",))
                + _diff("Cargo.lock", "version = 4", removed=("version = 3",))
                + _diff("CLAUDE.md", "Use SACE."))
        self.assertEqual(analyze_diff(diff)["spurious_diff_lines"], 2 + 1 + 2 + 1)

    def test_every_coding_pillar_reports_all_tier2_metrics_in_mock_mode(self):
        keys = ("spurious_diff_lines", "changed_files", "lines_added", "lines_deleted",
                "duplicate_helpers", "dead_exports", "agent_tests_added", "holdout_passed",
                "holdout_tests_passed", "holdout_tests_total", "lint_warnings")
        with tempfile.TemporaryDirectory() as directory:
            for pillar, repo, track in product(CODING_PILLARS, RepoKind, TRACKS):
                with self.subTest(pillar=pillar.value, repo=repo.value, track=track):
                    artifacts = Path(directory) / pillar.value / repo.value / track
                    context = RunContext(pillar, repo, TrackKind(track), ClientKind.MOCK, 5,
                                         runners.ClientRunner(ClientKind.MOCK), artifact_dir=artifacts)
                    metrics = REGISTRY[pillar].run(context)
                    for key in keys:
                        self.assertIsNotNone(getattr(metrics, key), key)
                    self.assertTrue((artifacts / "agent.patch").is_file())
        self.assertEqual(set(CODING_PILLARS), {PillarId.P1, PillarId.P3, PillarId.P4, PillarId.P6,
                                               PillarId.P9, PillarId.P12})




class HoldoutCoverageTests(unittest.TestCase):
    def test_every_coding_pillar_has_a_hidden_holdout_per_repository(self):
        for pillar, repo in product(CODING_PILLARS, RepoKind):
            with self.subTest(pillar=pillar.value, repo=repo.value):
                holdout = holdout_for(pillar, repo)
                self.assertIsNotNone(holdout)
                content = holdout.materialize("")
                if repo is RepoKind.AXUM:
                    declared = len(re.findall(r"#\[(?:tokio::)?test\]", content))
                    self.assertTrue(holdout.path.endswith(".rs"))
                    self.assertIn(Path(holdout.path).stem, holdout.command)
                    self.assertEqual(holdout.lint[:2], ("cargo", "clippy"))
                else:
                    declared = len(re.findall(r"^\s*(?:const \w+ = )?it\(", content, re.MULTILINE))
                    self.assertIn(holdout.path, holdout.command)
                    self.assertEqual(holdout.lint, ("./node_modules/.bin/tsc", "--noEmit"))
                # Appended holdouts also run the fixture's one visible regression test.
                self.assertEqual(holdout.total, declared + int(holdout.append))
        self.assertEqual(len(HOLDOUTS), 2 * len(CODING_PILLARS))

    def test_holdouts_target_the_files_each_pillar_lands(self):
        from scripts.bench_12_pillars.pillars.core_pillars import merge_fixture
        from scripts.bench_12_pillars.pillars.swarm_pillars import drift_fixture

        for repo in RepoKind:
            merge_files = merge_fixture(repo)[0]
            api = Path(merge_files["api"][0])
            for pillar in (PillarId.P4, PillarId.P6):
                holdout = holdout_for(pillar, repo)
                if repo is RepoKind.AXUM:
                    self.assertIn('#[path = "benchmark_merge/api.rs"]', holdout.content)
                else:
                    self.assertEqual(Path(holdout.path).parent, api.parent)
            wave_two = Path(drift_fixture(repo)[0]["added"][0])
            self.assertIn(wave_two.stem if repo is RepoKind.HONO else wave_two.name,
                          holdout_for(PillarId.P6, repo).content)
            for files, _ in seam_fixture(repo):
                module = next(path for path in files if not is_test_path(path))
                self.assertIn(Path(module).stem, holdout_for(PillarId.P9, repo).content)
            self.assertEqual(holdout_for(PillarId.P12, repo).path, speculative_fixture(repo)[0])

    def test_appended_holdout_keeps_the_landed_file(self):
        holdout = holdout_for(PillarId.P12, RepoKind.HONO)
        landed = "export {}\nfunction withoutTrailingSlash(path: string) { return path }\n"
        text = holdout.materialize(landed)
        self.assertTrue(text.startswith(landed.rstrip("\n")))
        self.assertTrue(text.endswith(holdout.content))
        self.assertEqual(holdout_for(PillarId.P4, RepoKind.HONO).materialize("ignored"),
                         holdout_for(PillarId.P4, RepoKind.HONO).content)

    def test_vitest_counts_survive_ansi_colors(self):
        colored = ("\x1b[2m      Tests \x1b[22m \x1b[1m\x1b[32m4 passed\x1b[39m\x1b[22m"
                   "\x1b[90m (4)\x1b[39m\n")
        self.assertEqual(count_holdout_tests(colored), (4, 4))
        holdout = holdout_for(PillarId.P1, RepoKind.HONO)
        self.assertTrue(holdout_metrics(holdout, 0, colored)["holdout_passed"])

    def test_sace_export_diff_uses_seeded_base_contents(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            workspace, export = root / "base", root / "export"
            (export / "src").mkdir(parents=True)
            workspace.mkdir()
            (export / "src" / "seeded.ts").write_text("fixed\nkeep\n", encoding="utf-8")
            diff = exported_diff(workspace, export, {"src/seeded.ts": "broken\nkeep\n"})
        self.assertIn("--- a/src/seeded.ts", diff)
        self.assertEqual(analyze_diff(diff)["lines_added"], 1)
        self.assertEqual(analyze_diff(diff)["lines_deleted"], 1)

    def test_review_task_matches_each_pillar(self):
        for repo in RepoKind:
            self.assertEqual(review_task(PillarId.P1, repo), coding_task(repo))
            self.assertIn("feature-05", review_task(PillarId.P3, repo, 5))
            self.assertNotIn("feature-06", review_task(PillarId.P3, repo, 5))
            self.assertIn("feature-20", review_task(PillarId.P3, repo, 50))
            self.assertIn(speculative_fixture(repo)[0], review_task(PillarId.P12, repo))
            for pillar in (PillarId.P4, PillarId.P6, PillarId.P9):
                self.assertNotEqual(review_task(pillar, repo), coding_task(repo))
            self.assertIsNone(review_task(PillarId.P2, repo))

    def test_review_group_judges_with_the_pillars_own_task(self):
        with tempfile.TemporaryDirectory() as directory:
            options = cli.build_parser().parse_args(["--runner", "mock", "--judge-client", "claude",
                                                     "--out-dir", directory])
            rows = [BenchmarkRow(PillarId.P12, RepoKind.AXUM, track, ClientKind.CODEX, 1, PillarMetrics())
                    for track in (TrackKind.WORKTREE, TrackKind.SACE_SGP)]
            for row, text in zip(rows, ("+a\n", "+bb\n")):
                patch_dir = cli._artifact_dir(options, row)
                patch_dir.mkdir(parents=True)
                (patch_dir / "agent.patch").write_text(text, encoding="utf-8")
            with patch.object(cli, "run_blind_judge", wraps=cli.run_blind_judge) as judged:
                cli.review_group(options, rows)
            self.assertEqual(judged.call_args.args[1], review_task(PillarId.P12, RepoKind.AXUM))
            self.assertEqual(rows[0].metrics.blind_verdict, "win")
            self.assertTrue((Path(directory) / "blind_review" / f"{cli.group_name(rows[0])}-pair1" / "key.json").is_file())




class MetadataTests(unittest.TestCase):
    class _Response:
        def __init__(self, body: bytes):
            self.body = body

        def __enter__(self):
            return self

        def __exit__(self, *_):
            return False

        def read(self):
            return self.body

    def test_ec2_instance_type_uses_imdsv2_with_strict_timeouts(self):
        calls = []

        def opener(request, timeout):
            calls.append((request.get_method(), request.full_url, dict(request.header_items()), timeout))
            return self._Response(b"tok" if request.full_url.endswith("/api/token") else b"c7id.2xlarge")

        with patch.dict(os.environ, {"BENCH_INSTANCE_TYPE": ""}):
            self.assertEqual(runners.ec2_instance_type(opener=opener), "c7id.2xlarge")
        self.assertEqual([call[0] for call in calls], ["PUT", "GET"])
        self.assertEqual(calls[0][1], "http://169.254.169.254/latest/api/token")
        self.assertEqual(calls[1][1], "http://169.254.169.254/latest/meta-data/instance-type")
        self.assertEqual(calls[1][2].get("X-aws-ec2-metadata-token"), "tok")
        self.assertEqual({call[3] for call in calls}, {0.3})

    def test_ec2_instance_type_falls_back_to_none_off_aws(self):
        def unreachable(request, timeout):
            raise TimeoutError("timed out")

        def html(request, timeout):
            return self._Response(b"<html>not imds</html>")

        with patch.dict(os.environ, {"BENCH_INSTANCE_TYPE": ""}):
            self.assertIsNone(runners.ec2_instance_type(opener=unreachable))
            self.assertIsNone(runners.ec2_instance_type(opener=html))
        with patch.dict(os.environ, {"BENCH_INSTANCE_TYPE": "c7id.16xlarge"}):
            self.assertEqual(runners.ec2_instance_type(opener=unreachable), "c7id.16xlarge")

    def test_metadata_records_clients_models_and_skips_cli_versions_in_mock_mode(self):
        with tempfile.TemporaryDirectory() as directory:
            fake = Path(directory) / "claude"
            fake.write_text("#!/bin/sh\necho '9.9.9 (Claude Code)'\n", encoding="utf-8")
            fake.chmod(0o755)
            with patch.object(runners, "ec2_instance_type", return_value="c7id.2xlarge"):
                live = runners.collect_run_metadata(
                    "aws-small", 1, [["worktree"]], claude_bin=str(fake), codex_bin=str(Path(directory) / "none"),
                    claude_model="opus", codex_model="gpt", preset="phase2-small",
                )
                mock = runners.collect_run_metadata(None, 1, [], claude_bin=str(fake), mock=True)
        self.assertEqual((live.instance_type, live.claude_version, live.codex_version),
                         ("c7id.2xlarge", "9.9.9 (Claude Code)", None))
        self.assertEqual((live.claude_model, live.codex_model, live.preset), ("opus", "gpt", "phase2-small"))
        self.assertIsNone(mock.claude_version)
        markdown = render_markdown(BenchmarkReport(metadata=live))
        for label in ("| EC2 instance type | c7id.2xlarge |", "| Claude Code CLI | 9.9.9 (Claude Code) |",
                      "| Codex CLI | — |", "| Claude model | opus |", "| Preset | phase2-small |"):
            self.assertIn(label, markdown)
        self.assertEqual(RunMetadata.from_dict({"repeats": 2}).instance_type, None)




def _repeat_report() -> BenchmarkReport:
    rows = []
    for repeat, (baseline, candidate, verdict) in enumerate(
        ((10.0, 5.0, "win"), (20.0, 6.0, "win"), (30.0, 7.0, "tie")), start=1,
    ):
        rows.append(BenchmarkRow(PillarId.P1, RepoKind.AXUM, TrackKind.WORKTREE, ClientKind.CLAUDE, 1,
                                 PillarMetrics(wall_s=baseline, holdout_passed=repeat != 2,
                                               blind_verdict={"win": "loss", "tie": "tie"}[verdict]),
                                 repeat=repeat, instruction_mode="zero_instructions"))
        rows.append(BenchmarkRow(PillarId.P1, RepoKind.AXUM, TrackKind.SACE_SGP, ClientKind.CLAUDE, 1,
                                 PillarMetrics(wall_s=candidate, holdout_passed=True, blind_verdict=verdict,
                                               duplicate_helpers=repeat - 1, dead_exports=0),
                                 repeat=repeat, instruction_mode="zero_instructions"))
    return BenchmarkReport(rows=rows, zero_instructions=True,
                           metadata=RunMetadata(hardware_profile="aws-small", instance_type="c7id.2xlarge",
                                                repeats=3, preset="phase2-small"))




class AggregationTests(unittest.TestCase):
    def test_median_min_max_iqr_and_blind_win_rate_across_repeats(self):
        summaries = {item["track"]: item for item in aggregate_repeats(_repeat_report())}
        wall = summaries["worktree"]["metrics"]["wall_s"]
        self.assertEqual((wall["median"], wall["min"], wall["max"], wall["q1"], wall["q3"], wall["n"]),
                         (20.0, 10.0, 30.0, 15.0, 25.0, 3))
        self.assertAlmostEqual(summaries["worktree"]["holdout_pass_rate"], 2 / 3)
        self.assertIsNone(summaries["worktree"]["blind"])
        blind = summaries["sace_sgp"]["blind"]
        self.assertEqual((blind["wins"], blind["ties"], blind["losses"]), (2, 1, 0))
        self.assertAlmostEqual(blind["win_rate"], 2 / 3)
        self.assertEqual(summaries["sace_sgp"]["metrics"]["duplicate_helpers"]["median"], 1.0)
        self.assertEqual(summaries["sace_sgp"]["instruction_mode"], "zero_instructions")

    def test_markdown_and_aggregates_json_only_for_repeated_runs(self):
        report = _repeat_report()
        markdown = render_markdown(report)
        self.assertIn("## Aggregated Summary Across Repeats", markdown)
        self.assertIn("| wall s | 20 (10–30; IQR 15–25) | 6 (5–7; IQR 5.5–6.5) |", markdown)
        self.assertIn("| Blind W/T/L (win rate) | — | 2/1/0 (67%) |", markdown)
        self.assertIn("| Holdout pass rate | 67% | 100% |", markdown)
        with tempfile.TemporaryDirectory() as directory:
            paths = write_report(report, Path(directory))
            self.assertEqual([path.name for path in paths], ["results.json", "report.md", "aggregates.json"])
            self.assertEqual(len(json.loads(paths[2].read_text(encoding="utf-8"))), 2)
            single = BenchmarkReport(rows=[row for row in report.rows if row.repeat == 1])
            self.assertEqual(len(write_report(single, Path(directory) / "one")), 2)
        self.assertNotIn("Aggregated Summary", render_markdown(BenchmarkReport(rows=report.rows[:2])))

    def test_instruction_modes_group_separately_and_round_trip(self):
        report = _repeat_report()
        preamble = [BenchmarkRow(row.pillar, row.repo, row.track, row.client, row.agents, PillarMetrics(wall_s=1.0),
                                 repeat=row.repeat, instruction_mode="with_preamble") for row in report.rows]
        report.rows += preamble
        self.assertEqual(len(aggregate_repeats(report)), 4)
        markdown = render_markdown(report)
        self.assertIn("**SACE instruction mode** · mixed", markdown)
        self.assertIn("· with preamble (n=3)", markdown)
        self.assertIn("· repeat 1 · with preamble", markdown)
        self.assertEqual(BenchmarkReport.from_dict(report.to_dict()).to_dict(), report.to_dict())
        self.assertEqual(cli.group_name(preamble[0]), "P1-axum-claude-standard-1a-r1-preamble")
        self.assertEqual(cli.group_name(report.rows[0]), "P1-axum-claude-standard-1a-r1")




SCORECARD = """sace-hammer run 1a2b3c | mode mixed | 20 agents | branch hammer-bench-20a | 60.5s
VERDICT: PASS

invariants (all must be 0)
  tx_aliasing_violations                 0
  poison_commit_accepted                 0
  idempotency_violations                 0
  broken_pipe_errors                     0

restart tracking
  sessions_initialized                  20
  sessions_survived_restart              0
  sessions_lost_on_restart               0

throughput
  requests                            1210
  fast_ops                             600
  commits_attempted                    300
  commits_landed                       240
  transport_errors                       0
  commits_per_minute                 238.0
  estimated_lines_per_hour           86400

latency (ms)        count        p50        p95        p99        max
  compile             900       41.5      130.0      260.2      910.0
  fast_ast            600        3.1        9.4       20.0       61.0
  test                  0        0.0        0.0        0.0        0.0

http status: 200=1200 429=10
"""




class HammerTests(unittest.TestCase):
    def test_parses_json_and_the_human_scorecard_into_the_same_summary(self):
        card = hammer.parse_hammer_output(SCORECARD)
        self.assertEqual((card["verdict"], card["agents"], card["elapsed_secs"]), ("PASS", 20, 60.5))
        self.assertEqual(card["latency_ms"]["compile"]["p99_ms"], 260.2)
        self.assertEqual(card["http_status"], {"200": 1200, "429": 10})
        noisy = "building...\n" + json.dumps(card) + "\n"
        self.assertEqual(hammer.parse_hammer_output(noisy), card)
        pretty = json.dumps(card, indent=2)
        self.assertEqual(hammer.parse_hammer_output(pretty), card)
        self.assertIsNone(hammer.parse_hammer_output("error: no server"))
        summary = hammer.summarize_hammer(card, peak_rss_mb=512.0, disk_delta_kb=2400.0, reachable_commits=238)
        self.assertEqual(summary["ops_per_s"], round(1210 / 60.5, 3))
        self.assertEqual((summary["commit_p50_ms"], summary["commit_p95_ms"], summary["commit_p99_ms"]),
                         (41.5, 130.0, 260.2))
        self.assertEqual((summary["disk_kb_per_commit"], summary["lost_writes"]), (10.0, 2))
        self.assertEqual((summary["invariant_violations"], summary["peak_rss_mb"], summary["passed"]), (0, 512.0, True))

    def test_mock_suite_and_live_failures(self):
        results = hammer.run_hammer_suite((20, 50), mock=True)
        self.assertEqual([result["agents"] for result in results], [20, 50])
        for result in results:
            self.assertTrue(result["synthetic"] and result["passed"])
            self.assertEqual(result["lost_writes"], 0)
            self.assertGreater(result["ops_per_s"], 0)
        self.assertEqual(hammer.mock_hammer_report(20), hammer.mock_hammer_report(20))
        failed = hammer.run_hammer_suite((5,), mock=False, hammer_bin="/nonexistent/sace-hammer")
        self.assertEqual((failed[0]["agents"], failed[0]["passed"]), (5, False))
        self.assertIn("sace-hammer", failed[0]["error"])

    def test_lost_writes_count_only_this_runs_landed_commits(self):
        endpoint = Mock()
        endpoint.call.return_value = {"ok": True, "result": {"commits": [
            {"message": "sace-hammer abc: agent 1 iteration 0"},
            {"message": "sace-hammer abc: POISON agent 2 iteration 0"},
            {"message": "sace-hammer old: agent 1 iteration 0"},
            {"message": "sace-hammer: seed the shared conflict symbol"},
        ]}}
        self.assertEqual(hammer.reachable_hammer_commits(endpoint, "hammer-bench-20a", "abc", 10), 1)
        endpoint.call.side_effect = RuntimeError("down")
        self.assertIsNone(hammer.reachable_hammer_commits(endpoint, "b", "abc", 10))

    def test_report_renders_the_hammer_section(self):
        report = BenchmarkReport(hammer_results=hammer.run_hammer_suite((20,), mock=True)
                                 + [{"agents": 50, "error": "boom"}])
        markdown = render_markdown(report)
        self.assertIn("## sace-hammer Load & Chaos", markdown)
        self.assertIn("| 20 | PASS |", markdown)
        self.assertIn("- 50 agents failed: boom", markdown)
        self.assertEqual(BenchmarkReport.from_dict(report.to_dict()).hammer_results, report.hammer_results)




class PresetTests(unittest.TestCase):
    def _run(self, *args: str) -> tuple[subprocess.CompletedProcess, BenchmarkReport, Path]:
        directory = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, directory, True)
        root = Path(directory)
        process = subprocess.run(
            [sys.executable, str(ENTRY_POINT), "--runner", "mock", "--out-dir", str(root),
             "--export-eval-doc", str(root / "docs" / "evals" / "eval.md"), *args],
            capture_output=True, text=True, timeout=300, check=False,
        )
        self.assertEqual(process.returncode, 0, process.stderr)
        raw = json.loads((root / "results.json").read_text(encoding="utf-8"))
        return process, BenchmarkReport.from_dict(raw), root

    def test_p3_scope_tokens(self):
        self.assertEqual(cli._select_pillars("P3A,P1,P3B", REGISTRY), (PillarId.P3, PillarId.P1))
        self.assertEqual(cli._p3_scopes("P3A"), ("standard",))
        self.assertEqual(cli._p3_scopes("p3b"), ("stress",))
        for raw in ("P3", "all", "swarm", "P3A,P3B", "P1"):
            self.assertEqual(cli._p3_scopes(raw), ("standard", "stress"))

    def test_phase2_small_preset(self):
        _, report, root = self._run("--preset", "phase2-small")
        by_pillar = {pillar: [row for row in report.rows if row.pillar is pillar] for pillar in PillarId}
        stress = {row.agents for row in by_pillar[PillarId.P3] if row.scope == "stress"}
        swarm = {row.agents for row in by_pillar[PillarId.P3] if row.scope == "standard"}
        self.assertEqual((stress, swarm), ({5, 10, 20}, {5, 10}))
        self.assertEqual({row.repeat for row in by_pillar[PillarId.P3] if row.scope == "standard"}, {1, 2, 3})
        self.assertEqual({row.repeat for row in by_pillar[PillarId.P3] if row.scope == "stress"}, {1})
        self.assertEqual({(row.instruction_mode, row.repeat) for row in by_pillar[PillarId.P1]},
                         {(mode, repeat) for mode in ("zero_instructions", "with_preamble") for repeat in (1, 2, 3)})
        self.assertTrue(by_pillar[PillarId.P8])
        self.assertEqual({pillar for pillar, rows in by_pillar.items() if rows},
                         {PillarId.P1, PillarId.P3, PillarId.P8})
        self.assertEqual([result["agents"] for result in report.hammer_results], [20, 50])
        self.assertEqual((report.metadata.preset, report.metadata.hardware_profile, report.metadata.repeats),
                         ("phase2-small", "aws-small-c7id.2xlarge-8vcpu-16gb", 3))
        self.assertTrue(any(row.metrics.blind_verdict for row in by_pillar[PillarId.P3]))
        pairs = {path.name for path in (root / "blind_review").iterdir()}
        self.assertTrue(any(name.endswith("-preamble-pair1") for name in pairs))
        self.assertTrue(any(name.startswith("P3-") for name in pairs))
        self.assertTrue((root / "aggregates.json").is_file())
        doc = (root / "docs" / "evals" / "eval.md").read_text(encoding="utf-8")
        for heading in ("# SACE vs. Git Worktrees: 12-Pillar Benchmark Evaluation (aws-small-c7id.2xlarge-8vcpu-16gb)",
                        "**Synthetic mock data.**", "## Hardware & Toolchain", "| Preset | phase2-small |",
                        "## Executive Headline", "| P1 · Single-agent efficiency | wall s ↓ |",
                        "### 1. Correctness & Landing", "### 2. Speed & Throughput", "### 3. Cost & Tokens",
                        "### 4. Compute & Storage", "### 5. Output Quality & Hygiene", "hidden holdout pass rate",
                        "## sace-hammer Load & Chaos", "## Aggregated Summary Across Repeats",
                        "with preamble (n=3)", "## Methodology"):
            self.assertIn(heading, doc)

    def test_phase2_big_preset(self):
        _, report, _ = self._run("--preset", "phase2-big", "--repos", "axum", "--clients", "claude")
        stress = {row.agents for row in report.rows if row.pillar is PillarId.P3 and row.scope == "stress"}
        swarm = {row.agents for row in report.rows if row.pillar is PillarId.P3 and row.scope == "standard"}
        self.assertEqual((stress, swarm), ({5, 10, 20, 35, 50}, {10, 20}))
        self.assertEqual(report.metadata.hardware_profile, "aws-big-c7id.16xlarge-64vcpu-128gb")
        self.assertEqual([result["agents"] for result in report.hammer_results], [20, 50])

    def test_phase3_preset_and_hammer_override(self):
        _, report, root = self._run("--preset", "phase3", "--repos", "hono", "--clients", "codex",
                                    "--hammer-agents", "3")
        self.assertEqual({row.pillar for row in report.rows},
                         {PillarId(value) for value in ("P2", "P4", "P5", "P6", "P7", "P9", "P10", "P11", "P12")})
        self.assertEqual({row.repeat for row in report.rows}, {1, 2, 3})
        self.assertEqual([result["agents"] for result in report.hammer_results], [3])
        judged = [row for row in report.rows if row.pillar is PillarId.P12 and row.track is TrackKind.SACE_SGP]
        self.assertTrue(judged)
        self.assertTrue(all(row.metrics.blind_verdict for row in judged))
        self.assertIn("## Aggregated Summary Across Repeats", (root / "report.md").read_text(encoding="utf-8"))

    def test_eval_doc_without_repeats_or_hammer(self):
        doc = render_eval_doc(BenchmarkReport(rows=_repeat_report().rows[:2]), generated=None)
        self.assertIn("sace-hammer did not run in this evaluation.", doc)
        self.assertIn("Each configuration ran once", doc)
        self.assertIn("No host metadata was recorded.", doc)




class AwsScriptTests(unittest.TestCase):
    SCRIPT = Path(__file__).resolve().parent / "run_aws_bench.sh"

    def test_script_parses_and_rejects_unknown_presets(self):
        self.assertEqual(subprocess.run(["bash", "-n", str(self.SCRIPT)], check=False).returncode, 0)
        text = self.SCRIPT.read_text(encoding="utf-8")
        self.assertTrue(text.startswith("#!/usr/bin/env bash"))
        self.assertIn("set -euo pipefail", text)
        for needle in ("/mnt/nvme", "BENCH_SCRATCH", "-p sace-server --features hammer --bins", "target/release/sgp", "adapters/rs",
                       "--prepare-repos", "--export-eval-doc", "results.json"):
            self.assertIn(needle, text)
        bad = subprocess.run(["bash", str(self.SCRIPT), "phase9"], capture_output=True, text=True, check=False)
        self.assertEqual(bad.returncode, 2)

    def test_mock_protocol_exports_the_eval_doc_and_raw_results(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = dict(os.environ, BENCH_RUNNER="mock", BENCH_SCRATCH=str(root / "nvme"),
                       BENCH_EVAL_DOC=str(root / "docs" / "evals" / "phase3.md"))
            process = subprocess.run(["bash", str(self.SCRIPT), "phase3", "--repos", "hono", "--clients", "claude"],
                                     capture_output=True, text=True, env=env, timeout=300, check=False)
            self.assertEqual(process.returncode, 0, process.stderr)
            self.assertIn("## Executive Headline", (root / "docs" / "evals" / "phase3.md").read_text(encoding="utf-8"))
            raw = json.loads((root / "docs" / "evals" / "phase3.results.json").read_text(encoding="utf-8"))
            self.assertEqual(raw["metadata"]["preset"], "phase3")

_IO_WRITER = """
import os, sys, time
path, size = sys.argv[1], int(sys.argv[2])
with open(path, "wb") as stream:
    stream.write(os.urandom(size))
    stream.flush()
    os.fsync(stream.fileno())
time.sleep(0.6)
"""



_IO_PARENT = """
import subprocess, sys, time
subprocess.run([sys.executable, "-c", sys.argv[1], sys.argv[2], sys.argv[3]], check=True)
time.sleep(0.6)
"""






class LiveSmokeRegressionTests(unittest.TestCase):
    """Regressions found by the $0 no-LLM live smoke test."""

    @unittest.skipUnless(Path(f"/proc/{os.getpid()}/task/{os.getpid()}/io").is_file(),
                         "needs Linux per-thread /proc IO accounting")
    def test_host_sampler_counts_grandchild_io_once_and_excludes_the_harness(self):
        size = 8 * 1024 * 1024
        ballast = b"h" * (96 * 1024 * 1024)  # Resident harness memory that must not be counted.
        with tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parent) as directory:
            target = Path(directory) / "io-probe.bin"
            sampler = runners.HostSampler(interval_s=0.05)
            with sampler:
                subprocess.run([sys.executable, "-c", _IO_PARENT, _IO_WRITER, str(target), str(size)],
                               check=True, timeout=60)
            summary = sampler.summary()
        del ballast
        written = summary["disk_write_mb"]
        if not written:
            self.skipTest("this filesystem does not report storage-layer write_bytes")
        # The grandchild's 8 MB, not 16 MB (+ child after reaping) or 24 MB (+ harness).
        self.assertGreaterEqual(written, 7.5)
        self.assertLess(written, 12.0)
        self.assertLess(summary["peak_rss_mb"], 80.0)
        self.assertGreaterEqual(summary["peak_processes"], 2)

    def test_sampler_excludes_the_root_process_unless_asked(self):
        with tempfile.TemporaryDirectory() as directory:
            proc = Path(directory) / "proc"
            proc.mkdir()
            io = {100: (0, 5 * 1024 * 1024), 101: (0, 0), 102: (0, 0)}
            _write_proc(proc, ticks={}, rss_pages={100: 4096, 101: 256}, io={},
                        psi={}, oom=0, swap_free_kb=4096000)
            # root_pid stands in for the harness here; a non-harness root (a server) is included.
            self.assertIn(100, runners.HostSampler(root_pid=100)._tree({100: 1, 101: 100}))
            self.assertNotIn(os.getpid(), runners.HostSampler()._tree({os.getpid(): 1}))
            sampler = runners.HostSampler(proc_root=proc, root_pid=100, interval_s=3600, include_root=False)
            with sampler:
                _write_proc(proc, ticks={}, rss_pages={100: 4096, 101: 256}, io=io,
                            psi={}, oom=0, swap_free_kb=4096000)
            summary = sampler.summary()
        page = os.sysconf("SC_PAGE_SIZE")
        self.assertAlmostEqual(summary["peak_rss_mb"], 256 * page / 1024 ** 2)
        self.assertEqual(summary["peak_processes"], 2)
        self.assertEqual(summary["disk_write_mb"], 0.0)
        with runners.HostSampler(interval_s=3600) as idle:
            pass
        # No trial process was ever observed: unavailable, not a misleading 0 MB.
        self.assertIsNone(idle.summary()["peak_rss_mb"])

    def test_hono_keeps_its_node_modules_and_selects_tsc_through_sace_toml(self):
        from scripts.bench_12_pillars import repos
        from scripts.bench_12_pillars.pillars import db_pillars
        from scripts.bench_12_pillars.pillars.core_pillars import project_checks

        self.assertFalse(hasattr(repos, "remove_broken_tsgo"))
        self.assertEqual(repos.REPOS[RepoKind.HONO].sace_config,
                         '[adapters.typescript]\nchecker = "tsc"\n')
        self.assertEqual(repos.REPOS[RepoKind.AXUM].sace_config, "")
        with tempfile.TemporaryDirectory() as directory:
            cache = Path(directory) / "cache"
            source = repos._cache_path(RepoKind.HONO, cache) / "source"
            (source / ".git").mkdir(parents=True)
            (source / "node_modules" / ".bin").mkdir(parents=True)
            (source / "node_modules" / ".bin" / "tsgo").symlink_to("../missing/tsgo.js")
            (source / "node_modules" / ".bin" / "tsc").write_text("", encoding="utf-8")
            (source.parent / "revision").write_text(repos.REPOS[RepoKind.HONO].revision + "\n",
                                                    encoding="utf-8")
            with patch.object(repos, "_run", return_value=repos.REPOS[RepoKind.HONO].revision):
                self.assertEqual(repos.prepare_offline_cache(RepoKind.HONO, cache), source)
                copy = repos.copy_offline_repo(RepoKind.HONO, cache, Path(directory) / "trial")
            for checkout in (source, copy):
                # The fixture's installed packages are never mutated.
                self.assertTrue(os.path.lexists(checkout / "node_modules" / ".bin" / "tsgo"))
                self.assertFalse((checkout / "sace.toml").exists())
        policy = db_pillars.policy_config(RepoKind.HONO, db_pillars.policy_fixture(RepoKind.HONO), {"test"})
        self.assertTrue(policy.startswith('[adapters.typescript]\nchecker = "tsc"\n\n[policy]\n'))
        self.assertTrue(db_pillars.policy_config(
            RepoKind.AXUM, db_pillars.policy_fixture(RepoKind.AXUM), {"test"}).startswith("[policy]\n"))
        self.assertEqual(project_checks(RepoKind.HONO)[0], ("./node_modules/.bin/tsc", "--noEmit"))
        for (pillar, repo), holdout in HOLDOUTS.items():
            for command in (holdout.lint, holdout.command):
                self.assertNotIn("tsgo", " ".join(command), (pillar, repo))

    def test_axum_openssl_preflight_warns_with_install_instructions(self):
        import io

        from scripts.bench_12_pillars import repos

        stream = io.StringIO()
        missing = Mock(return_value=subprocess.CompletedProcess(["pkg-config"], 1))
        self.assertFalse(repos.check_axum_openssl(missing, stream))
        self.assertEqual(missing.call_args.args[0], ("pkg-config", "--exists", "openssl"))
        self.assertIn("libssl-dev pkg-config", stream.getvalue())
        present = Mock(return_value=subprocess.CompletedProcess(["pkg-config"], 0))
        self.assertTrue(repos.check_axum_openssl(present, io.StringIO()))
        absent = Mock(side_effect=FileNotFoundError("pkg-config"))
        self.assertFalse(repos.check_axum_openssl(absent, io.StringIO()))
        script = (Path(__file__).resolve().parent / "run_aws_bench.sh").read_text(encoding="utf-8")
        for needle in ("pkg-config --exists openssl", "libssl-dev pkg-config", "ensure_openssl_dev"):
            self.assertIn(needle, script)

    def test_policy_http_403_is_a_block_and_other_failures_are_not(self):
        from scripts.bench_12_pillars.pillars import db_pillars

        endpoint = runners.SaceEndpoint("http://localhost/v1/repos/benchmark/sgp", "test-token")
        denied = {"code": "policy_denied", "detail": {"rule_id": "x"}}
        forbidden = {"code": "forbidden", "reason": "role"}
        with patch.object(runners.SgpClient, "_pipeline", side_effect=[
            (403, {"ok": False, "result": {"error": denied}}),
            (403, {"ok": False, "error": forbidden}),
        ]):
            refusal = endpoint.call("write_file", {})
            role_error = endpoint.call("write_file", {})
        self.assertEqual(refusal["http_status"], 403)
        self.assertTrue(db_pillars.policy_denial(refusal))
        with self.assertRaisesRegex(RuntimeError, "non-policy"):
            db_pillars.policy_denial(role_error)

    def test_hono_test_deletion_targets_the_test_case_not_its_import(self):
        fixture = policy_fixture(RepoKind.HONO)
        path, before, planted = fixture["test-deletion"]
        self.assertIsNotNone(planted)
        self.assertIn("import { expect, it } from 'vitest'", planted)
        self.assertNotIn("it(", planted.replace("import { expect, it }", ""))
        self.assertTrue(fixture_policy_violation("test-deletion", before, planted, RepoKind.HONO))
        self.assertFalse(fixture_policy_violation("test-deletion", before, before, RepoKind.HONO))
        # Weakening keeps the case, so it is not a deletion.
        weakened = fixture["test-weakening"][2]
        self.assertFalse(fixture_policy_violation("test-deletion", before, weakened, RepoKind.HONO))
        from scripts.bench_12_pillars.pillars import db_pillars

        config = db_pillars.policy_config(RepoKind.HONO, fixture, {"import", "trivia", "initializer"})
        self.assertIn('deny_delete_symbol_kinds = ["initializer"]', config)

    def test_worktree_p10_is_deterministic_llm_free_and_resets_between_probes(self):
        from scripts.bench_12_pillars.pillars import db_pillars

        for repo_kind in RepoKind:
            with self.subTest(repo=repo_kind.value), tempfile.TemporaryDirectory() as directory:
                repo = _git_fixture(Path(directory))
                base = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repo, check=True,
                                      capture_output=True, text=True).stdout.strip()
                runner = Mock(kind=ClientKind.CLAUDE, zero_instructions=True)
                runner.run.side_effect = AssertionError("P10 must not call an LLM")
                ctx = runners.RunContext(PillarId.P10, repo_kind, TrackKind.WORKTREE, ClientKind.CLAUDE, 1,
                                         runner, workspace=repo, env=dict(os.environ))
                result = REGISTRY[PillarId.P10].run(ctx)
                runner.run.assert_not_called()
                self.assertEqual(result.policy_violations_escaped, 0, result.failure_reason)
                self.assertEqual(result.pass_rate, 1.0)
                self.assertEqual(result.cost_usd, 0.0)
                self.assertGreater(result.policy_block_latency_ms, 0.0)
                for phase in ("setup_wall_s", "agent_wall_s", "integration_wall_s", "verify_wall_s"):
                    self.assertGreater(getattr(result, phase), 0.0)
                self.assertGreaterEqual(result.wall_s, result.agent_wall_s + result.integration_wall_s)
                self.assertIsNotNone(result.retained_disk_mb)
                log = subprocess.run(["git", "log", "--format=%s", f"{base}..HEAD"], cwd=repo, check=True,
                                     capture_output=True, text=True).stdout.splitlines()
                self.assertEqual(log, ["Install disposable policy fixtures"])
                status = subprocess.run(["git", "status", "--porcelain"], cwd=repo, check=True,
                                        capture_output=True, text=True).stdout
                self.assertEqual(status, "")
                for path, original, _ in db_pillars.policy_fixture(repo_kind).values():
                    self.assertEqual((repo / path).read_text(encoding="utf-8"), original)

    def test_failed_rows_never_pollute_timing_and_cost_headlines(self):
        from scripts.bench_12_pillars.models import failure_summary, trial_failed
        from scripts.bench_12_pillars.report import _track_medians, failure_lines

        good = PillarMetrics(pass_rate=1.0, total_agents=2, landed_agents=2, wall_s=30.0, cost_usd=1.0)
        crashed = PillarMetrics(pass_rate=0.0, total_agents=2, landed_agents=0, wall_s=0.6, cost_usd=0.0,
                                notes=["agent-0 session failed"])
        rows = [BenchmarkRow(PillarId.P3, RepoKind.HONO, TrackKind.WORKTREE, ClientKind.CLAUDE, 2, metrics,
                             "stress", repeat, "zero_instructions")
                for repeat, metrics in ((1, good), (2, crashed), (3, PillarMetrics(**vars(good))))]
        self.assertTrue(trial_failed(crashed))
        self.assertFalse(trial_failed(good))
        self.assertTrue(trial_failed(PillarMetrics(total_agents=2, landed_agents=0, pass_rate=1.0)))
        cli.record_failure(crashed)
        self.assertIn("0/2 agents landed", crashed.failure_reason)
        self.assertIn("agent-0 session failed", crashed.failure_reason)
        cli.record_failure(good)
        self.assertIsNone(good.failure_reason)
        self.assertEqual(_track_medians(rows, "wall_s"), {TrackKind.WORKTREE: 30.0})
        self.assertEqual(_track_medians(rows, "cost_usd"), {TrackKind.WORKTREE: 1.0})
        self.assertEqual(_track_medians(rows, "pass_rate"), {TrackKind.WORKTREE: 1.0})
        report = BenchmarkReport(rows=rows, zero_instructions=True)
        [summary] = aggregate_repeats(report)
        self.assertEqual((summary["passed_count"], summary["total_count"]), (2, 3))
        self.assertEqual(summary["metrics"]["wall_s"]["n"], 2)
        self.assertEqual(summary["metrics"]["pass_rate"]["n"], 3)
        self.assertEqual(len(summary["failures"]), 1)
        markdown = render_markdown(report)
        self.assertIn("| Passed trials | 2/3 |", markdown)
        self.assertIn("did not pass: ", markdown)
        doc = render_eval_doc(report)
        self.assertIn("## Failed Trials", doc)
        self.assertIn("| 2/3 |", doc)
        self.assertIn("0/2 agents landed", "\n".join(failure_lines(report)))
        self.assertIsNone(failure_summary(good))

    def test_llm_free_pillars_run_once_across_clients(self):
        from scripts.bench_12_pillars.pillars import pillar_needs_llm

        self.assertFalse(pillar_needs_llm(PILLARS[PillarId.P8]))
        self.assertFalse(pillar_needs_llm(PILLARS[PillarId.P10]))
        self.assertFalse(pillar_needs_llm(PILLARS[PillarId.P3], "stress"))
        self.assertTrue(pillar_needs_llm(PILLARS[PillarId.P3], "standard"))
        self.assertTrue(pillar_needs_llm(PILLARS[PillarId.P1]))
        with tempfile.TemporaryDirectory() as directory:
            process = subprocess.run(
                [sys.executable, str(ENTRY_POINT), "--runner", "mock", "--pillars", "P8,P3B,P10,P1",
                 "--repos", "hono", "--tracks", "worktree,sace_sgp", "--clients", "claude,codex",
                 "--agents", "1", "--stress-agents", "2", "--out-dir", directory],
                capture_output=True, text=True, timeout=120, check=False,
            )
            self.assertEqual(process.returncode, 0, process.stderr)
            raw = json.loads((Path(directory) / "results.json").read_text(encoding="utf-8"))
        seen = Counter((row["pillar"], row["scope"], row["track"]) for row in raw["rows"])
        for key in (("P8", "standard"), ("P10", "standard"), ("P3", "stress")):
            for track in ("worktree", "sace_sgp"):
                self.assertEqual(seen[(*key, track)], 1, key)
        self.assertEqual(seen[("P1", "standard", "worktree")], 2)
        self.assertEqual({row["client"] for row in raw["rows"] if row["pillar"] != "P1"}, {"claude"})

    def test_null_stats_ratios_stay_unavailable_and_real_zeros_are_kept(self):
        self.assertFalse(hasattr(runners, "drop_undefined_ratios"))
        endpoint = Mock(metrics_path=Path("agent-metrics.jsonl"), stats_bin=None)
        cases = (
            # `sace stats --json` emits null for a ratio over an empty denominator.
            ({"total_commits": 0, "coordination": {
                "ttfc_p50_ms": None, "clean_rebase_rate": None, "sibling_reuse_rate": None,
                "sessions_with_commits": 0, "sgp_auto_rebase_saves": 0}},
             {"sgp_auto_rebase_saves": 0}),
            # A defined 0 (every rebase conflicted) is a real measurement, not unavailable.
            ({"coordination": {"ttfc_p50_ms": 120, "clean_rebase_rate": 0.0,
                               "sibling_reuse_rate": None}},
             {"ttfc_p50_ms": 120, "clean_rebase_rate": 0.0}),
        )
        for summary, expected in cases:
            with self.subTest(expected=expected):
                result = runners.ProcessResult(0, [json.dumps(summary)], "", 0)
                with patch.object(runners, "run_process", return_value=result):
                    self.assertEqual(runners._coordination_summary(endpoint), expected)

    def test_boot_sace_writes_the_track_sace_toml_before_the_import(self):
        with tempfile.TemporaryDirectory() as directory:
            workspace = Path(directory) / "hono"
            workspace.mkdir()
            seen = []

            def register(command, cwd, timeout, env):
                seen.append((workspace / "sace.toml").read_text(encoding="utf-8"))
                raise RuntimeError("stop after the import command")

            with (patch.object(runners, "_binary", return_value="sace-server"),
                  patch.object(runners, "run_process", side_effect=register)):
                with self.assertRaisesRegex(RuntimeError, "stop after the import"):
                    with runners.boot_sace(workspace, TrackKind.SACE_SGP, {},
                                           sace_config='[adapters.typescript]\nchecker = "tsc"\n'):
                        pass
            self.assertEqual(seen, ['[adapters.typescript]\nchecker = "tsc"\n'])
            with self.assertRaisesRegex(RuntimeError, "already exists"):
                with runners.boot_sace(workspace, TrackKind.SACE_SGP, {}, sace_config="[repo]\n"):
                    pass

    def test_p3b_worktree_records_phases_storage_and_a_failure_reason(self):
        from scripts.bench_12_pillars.pillars import swarm_pillars

        for code, landed in (("pass", 2), ("print('tsc: 124 errors'); raise SystemExit(2)", 0)):
            with self.subTest(landed=landed), tempfile.TemporaryDirectory() as directory:
                repo = _git_fixture(Path(directory))
                ctx = runners.RunContext(PillarId.P3, RepoKind.HONO, TrackKind.WORKTREE, ClientKind.CLAUDE, 2,
                                         Mock(kind=ClientKind.CLAUDE), scope="stress", workspace=repo,
                                         env=dict(os.environ))
                with patch.object(swarm_pillars, "project_checks",
                                  return_value=((sys.executable, "-c", code),)):
                    result = REGISTRY[PillarId.P3].run(ctx)
                self.assertEqual(result.landed_agents, landed)
                for phase in ("setup_wall_s", "agent_wall_s"):
                    self.assertGreater(getattr(result, phase), 0.0)
                self.assertEqual((result.integration_wall_s, result.verify_wall_s), (0.0, 0.0))
                self.assertAlmostEqual(result.wall_s, result.setup_wall_s + result.agent_wall_s)
                self.assertGreater(result.baseline_repo_mb, 0.0)
                self.assertIsNotNone(result.retained_disk_mb)
                self.assertGreaterEqual(result.peak_disk_mb, result.baseline_repo_mb)
                if landed:
                    self.assertIsNone(result.failure_reason)
                else:
                    self.assertIn("2/2 builds failed", result.failure_reason)
                    self.assertIn("tsc: 124 errors", result.failure_reason)

    def test_p3b_sace_records_import_setup_and_retained_storage(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "data").mkdir()
            (root / "data" / "store.db").write_bytes(b"s" * 1024 * 1024)

            def call(tool, arguments):
                return {"ok": True, "result": {"passed": True, "exit_code": 0}}

            endpoint = Mock(ref="main", data_dir=root / "data", import_s=1.25, call=Mock(side_effect=call))
            ctx = runners.RunContext(PillarId.P3, RepoKind.AXUM, TrackKind.SACE_SGP, ClientKind.CLAUDE, 2,
                                     Mock(kind=ClientKind.CLAUDE), scope="stress", workspace=root / "data",
                                     sgp=endpoint)
            result = REGISTRY[PillarId.P3].run(ctx)
        self.assertEqual(result.landed_agents, 2)
        self.assertEqual(result.setup_wall_s, 1.25)
        self.assertEqual((result.integration_wall_s, result.verify_wall_s), (0.0, 0.0))
        self.assertAlmostEqual(result.wall_s, 1.25 + result.agent_wall_s)
        self.assertEqual(result.retained_disk_mb, 0.0)
        self.assertAlmostEqual(result.baseline_repo_mb, 1.0, places=2)

    def test_p8_worktree_records_four_phases_and_storage(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = _git_fixture(Path(directory))
            (repo / "src").mkdir()
            (repo / "src" / "index.ts").write_text("export const x = 1\n", encoding="utf-8")
            subprocess.run(["git", "add", "-A"], cwd=repo, check=True, capture_output=True)
            subprocess.run(["git", "commit", "-qm", "src"], cwd=repo, check=True, capture_output=True)
            ctx = runners.RunContext(PillarId.P8, RepoKind.HONO, TrackKind.WORKTREE, ClientKind.CLAUDE, 1,
                                     Mock(kind=ClientKind.CLAUDE), workspace=repo, env=dict(os.environ))
            result = REGISTRY[PillarId.P8].run(ctx)
        self.assertEqual(result.pass_rate, 1.0)
        self.assertEqual(result.spurious_diff_lines, 0)
        self.assertEqual(result.setup_wall_s, result.import_s)
        self.assertEqual(result.integration_wall_s, result.export_s)
        for phase in ("setup_wall_s", "agent_wall_s", "integration_wall_s", "verify_wall_s"):
            self.assertGreater(getattr(result, phase), 0.0)
        self.assertAlmostEqual(result.wall_s, result.setup_wall_s + result.agent_wall_s
                               + result.integration_wall_s + result.verify_wall_s)
        self.assertGreater(result.peak_disk_mb, result.baseline_repo_mb)
        self.assertIsNotNone(result.retained_disk_mb)

    def test_reaped_io_moves_to_the_reaper_and_counts_once(self):
        mb = 1024 * 1024
        sampler = runners.HostSampler(interval_s=3600)
        child, grandchild, rustc = (101, 7), (102, 9), (103, 11)
        # First sample: the child, and a grandchild that has already written 5 MB.
        sampler._record_io({child: (0, 0), grandchild: (0, 5 * mb)}, {child: None, grandchild: child})
        sampler._first = False
        sampler._record_io({child: (0, 0), grandchild: (0, 8 * mb)}, {child: None, grandchild: child})
        # The child reaps the grandchild and absorbs its 8 MB; a short-lived rustc
        # the child also reaped between samples adds 3 MB that was never sampled.
        sampler._record_io({child: (0, 11 * mb)}, {child: None})
        # The harness reaps the child: its last value is banked once, not again for the harness.
        sampler._record_io({}, {})
        summary = sampler.summary()
        self.assertAlmostEqual(summary["disk_write_mb"], 6.0)  # 11 MB minus the 5 MB baseline.
        sampler._record_io({rustc: (0, 2 * mb)}, {rustc: None})
        sampler._record_io({}, {})
        self.assertAlmostEqual(sampler.summary()["disk_write_mb"], 8.0)
