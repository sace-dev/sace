"""Offline coverage of direct SGP benchmark transport behavior."""

import json
import unittest
from unittest.mock import Mock, patch

from scripts.bench_12_pillars import runners
from scripts.bench_12_pillars.pillars.core_pillars import sace_call


class SgpClientTests(unittest.TestCase):
    """Exercise direct SGP requests and their benchmark result contracts."""

    def test_harness_posts_direct_sgp_with_stable_session(self):
        url = "http://127.0.0.1:9/v1/repos/benchmark/sgp?x=1"
        endpoint = runners.SaceEndpoint(url, "test-token")
        conn = Mock()
        replies = [
            {"ok": True, "result": {"tx_id": 7, "steps": [{"result": {}}]}},
            {"ok": True, "result": {"steps": [{"result": {"passed": True}}]}},
        ]
        conn.getresponse.side_effect = [
            Mock(status=200, read=lambda reply=reply: json.dumps(reply), getheader=lambda _, default: default)
            for reply in replies
        ]

        with patch("http.client.HTTPConnection", return_value=conn) as connect:
            self.assertEqual(sace_call(endpoint, "begin_tx", {"ref": "branch"}), {"tx_id": 7})
            self.assertEqual(sace_call(endpoint, "run_tests", {"tx_id": 7, "command": "python3"}),
                             {"passed": True})
        connect.assert_called_once_with("127.0.0.1:9", timeout=600)
        first, second = [item.args for item in conn.request.call_args_list]
        for method, path, _, headers in (first, second):
            self.assertEqual((method, path), ("POST", "/v1/repos/benchmark/sgp?x=1"))
            self.assertEqual(headers["Authorization"], "Bearer test-token")
            self.assertEqual(headers["Content-Type"], "application/json")
        self.assertTrue(first[3]["X-Sace-Session"])
        self.assertEqual(first[3]["X-Sace-Session"], second[3]["X-Sace-Session"])
        self.assertEqual(json.loads(first[2]), {
            "tx": {"ref": "branch", "keep_tx_on_error": False}, "steps": [{"op": "rebase"}],
        })
        self.assertEqual(json.loads(second[2]), {
            "tx": {"tx_id": 7, "keep_tx_on_error": True},
            "steps": [{"op": "test", "command": "python3"}],
        })

    def test_direct_sgp_retains_failed_test_receipt_and_typed_refusals(self):
        endpoint = runners.SaceEndpoint("http://localhost/v1/repos/benchmark/sgp", "test-token")
        red = {"passed": False, "exit_code": 1, "stdout": "FAILED test_example"}
        blocked = {"code": "policy_denied", "detail": {"rule_id": "forbidden-import"}}
        with patch.object(runners.SgpClient, "_pipeline", side_effect=[
            (200, {"ok": False, "result": {"error": {"code": "tool_error", "detail": red}}}),
            (403, {"ok": False, "result": {"error": blocked}}),
        ]):
            self.assertEqual(sace_call(endpoint, "run_tests", {"command": "python3"}), red)
            reply = endpoint.call("write_file", {"path": "example.py", "content": "x = 1\n"})
            self.assertFalse(reply["ok"])
            self.assertEqual(reply["http_status"], 403)
            self.assertEqual(reply["error"], blocked)

    def test_direct_sgp_preserves_batch_order_and_administration_operations(self):
        endpoint = runners.SaceEndpoint("http://localhost/v1/repos/benchmark/sgp", "test-token")
        batch = [{"result": {"container_id": "c"}}, {"result": {"symbol_id": "s"}}]
        with patch.object(runners.SgpClient, "_pipeline", side_effect=[
            (200, {"ok": True, "result": {"steps": batch}}),
            (200, {"ok": True, "result": {"steps": [{"result": {"ok": True}}]}}),
            (200, {"ok": True, "result": {"steps": [{"result": {"reclaimed_snapshots": 3}}]}}),
        ]) as pipeline:
            self.assertEqual(sace_call(endpoint, "stage_batch", {"tx_id": 7, "ops": [
                {"op": "create_container", "path": "fixture.py"},
                {"op": "create_symbol", "path": "fixture.py", "body": "def f(): return 1"},
            ]}), {"results": batch})
            self.assertTrue(sace_call(endpoint, "preview_merge", {"commits": ["a", "b"]})["ok"])
            self.assertEqual(sace_call(endpoint, "gc_sweep", {})["reclaimed_snapshots"], 3)
        self.assertEqual([call.args[0] for call in pipeline.call_args_list], [
            [{"op": "create", "scope": "container", "path": "fixture.py"},
             {"op": "create", "scope": "symbol", "path": "fixture.py", "body": "def f(): return 1"}],
            [{"op": "merge", "dry_run": True, "commits": ["a", "b"]}],
            [{"op": "gc"}],
        ])
        with patch.object(runners.SgpClient, "_request", side_effect=[
            (200, {"ok": True, "result": {"commits": [{"commit_id": "a"}]}}),
            (200, {"ok": True, "result": {"deleted": True}}),
        ]) as request:
            self.assertEqual(sace_call(endpoint, "log_commits", {"limit": 1}),
                             {"commits": [{"commit_id": "a"}]})
            self.assertEqual(sace_call(endpoint, "delete_branch", {"name": "bench/lane"}),
                             {"deleted": True})
        self.assertEqual([call.args for call in request.call_args_list], [
            ("GET", "/v1/repos/benchmark/commits?limit=1&ref=main"),
            ("DELETE", "/v1/repos/benchmark/branches/bench/lane"),
        ])

    def test_queued_sgp_checks_return_the_completed_receipt(self):
        endpoint = runners.SaceEndpoint("http://localhost/v1/repos/benchmark/sgp", "test-token")
        queued = {"status": "queued", "job_id": "job-1", "tx_id": 7}
        receipt = {"passed": False, "exit_code": 1, "stdout": "FAILED test_example"}
        finished = {**queued, "status": "completed", "test": receipt}

        def reply(result):
            return 200, {"ok": True, "result": {"steps": [{"result": result}]}}

        with patch.object(runners.SgpClient, "_pipeline", side_effect=[
            reply(queued), reply(finished),
        ]) as pipeline:
            self.assertEqual(sace_call(endpoint, "run_tests", {"tx_id": 7, "command": "python3"}), receipt)
        pipeline.assert_called_with([{"op": "test_status", "job_id": "job-1"}],
                                    {"tx_id": 7, "keep_tx_on_error": True})

    def test_standalone_benchmarks_can_import_direct_sgp(self):
        from scripts import swarm_bench, worktree_vs_sace_bench

        self.assertIs(swarm_bench.SgpClient, runners.SgpClient)
        self.assertIs(worktree_vs_sace_bench.SgpClient, runners.SgpClient)
