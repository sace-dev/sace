"""Unit tests for the Wave 5 isolated AWS benchmark driver (`aws_runner.py`, Issue #354)."""
from __future__ import annotations

from contextlib import redirect_stdout
from http.server import BaseHTTPRequestHandler, HTTPServer
import http.client
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest import mock
import urllib.error
import urllib.request

_SCRIPTS_DIR = Path(__file__).resolve().parents[2]
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))

from ab_eval import models, report as ab_report
from ab_eval.oracles import LAYERS, OracleBundle
from ab_eval.oracles import aws_isolation, aws_runner

_ANTHROPIC_SECRET = "sk-ant-test-secret-do-not-leak-987654"
_OPENAI_SECRET = "sk-openai-test-secret-do-not-leak-123456"
_ADMIN_TOKEN = "sace-admin-root-token-do-not-leak-abcdef"


def _make_boundary_fixture(root: Path, *, include_openai: bool = False) -> dict[str, str]:
    secret_dir = root / "secrets"
    oracle_dir = root / "oracles"
    work_dir = root / "work"
    for directory in (secret_dir, oracle_dir, work_dir):
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(directory, 0o700)
    anthropic_file = secret_dir / "ANTHROPIC_API_KEY"
    anthropic_file.write_text(_ANTHROPIC_SECRET + "\n", encoding="utf-8")
    os.chmod(anthropic_file, 0o600)
    if include_openai:
        openai_file = secret_dir / "OPENAI_API_KEY"
        openai_file.write_text(_OPENAI_SECRET + "\n", encoding="utf-8")
        os.chmod(openai_file, 0o600)
    token_file = work_dir / "sace.token"
    token_file.write_text(_ADMIN_TOKEN + "\n", encoding="utf-8")
    os.chmod(token_file, 0o600)
    return {
        "SACE_SECRET_DIR": str(secret_dir),
        "SACE_ORACLE_DIR": str(oracle_dir),
        "SACE_AGENT_USER": "bench-agent",
        "SACE_RUNNER_USER": "bench-runner",
        "SACE_TOKEN_FILE": str(token_file),
        "SACE_URL": "http://127.0.0.1:8443",
    }


def _tiny_python_bundle() -> OracleBundle:
    p2p = "from pathlib import Path\nassert Path('app.py').is_file()\n"
    oracle = (
        "import sys\n"
        "from pathlib import Path\n"
        "text = Path('app.py').read_text(encoding='utf-8')\n"
        "print('audit: PASS')\n"
        "if 'return a + b' in text:\n"
        "    print('acceptance: PASS')\n"
        "    print('properties: PASS')\n"
        "    print('integration: PASS')\n"
        "    sys.exit(0)\n"
        "print('acceptance: FAIL: wrong sum')\n"
        "print('properties: FAIL: wrong sum')\n"
        "print('integration: FAIL: wrong sum')\n"
        "sys.exit(1)\n"
    )
    return OracleBundle(
        task_id="T1",
        title="Tiny python sum fixture",
        agents=1,
        languages=("Python",),
        prompt="Fix add(a, b) in app.py to return a + b.",
        baseline_files={"app.py": "def add(a, b):\n    return a - b\n", "tests/p2p.py": p2p},
        p2p_command=["python3", "-I", "tests/p2p.py"],
        oracle_files={".heldout/oracle.py": oracle},
        oracle_command=["python3", "-I", ".heldout/oracle.py"],
        reference_files={"app.py": "def add(a, b):\n    return a + b\n"},
    )


def _with_uid(real_stat: os.stat_result, uid: int) -> os.stat_result:
    values = list(real_stat)
    values[4] = uid  # st_uid
    return os.stat_result(values)


class EnvironmentValidationTests(unittest.TestCase):
    """Verify fail-closed env, permission, tmpfs, ownership, and principal validation."""

    def test_valid_tmpfs_environment_and_redacted_repr(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env = _make_boundary_fixture(Path(tmp), include_openai=True)
            validated = aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            self.assertEqual(validated.agent_user, "bench-agent")
            self.assertEqual(validated.runner_user, "bench-runner")
            self.assertEqual(validated.secrets.anthropic_api_key, _ANTHROPIC_SECRET)
            self.assertEqual(validated.secrets.openai_api_key, _OPENAI_SECRET)
            self.assertEqual(validated.secrets.admin_token, _ADMIN_TOKEN)
            secret_repr = repr(validated.secrets)
            for secret in (_ANTHROPIC_SECRET, _OPENAI_SECRET, _ADMIN_TOKEN):
                self.assertNotIn(secret, secret_repr)

    def test_missing_required_env_vars_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = _make_boundary_fixture(Path(tmp))
            for key in aws_isolation.REQUIRED_ENV_VARS:
                with self.subTest(missing=key):
                    broken = dict(base)
                    broken.pop(key)
                    with self.assertRaises(aws_isolation.IsolationError):
                        aws_isolation.validate_environment(broken, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")

    def test_non_tmpfs_and_proc_mounts_parsing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root)
            with self.assertRaises(aws_isolation.IsolationError):
                aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "ext4")
            mounts = root / "mounts"
            secret_resolved = Path(env["SACE_SECRET_DIR"]).resolve()
            mounts.write_text(
                f"/dev/nvme0n1p1 / ext4 rw 0 0\n"
                f"tmpfs {secret_resolved.parent} tmpfs rw,nosuid,nodev 0 0\n",
                encoding="utf-8",
            )
            self.assertEqual(aws_isolation.filesystem_type(secret_resolved, mounts_path=mounts), "tmpfs")
            self.assertEqual(aws_isolation.filesystem_type(Path("/"), mounts_path=mounts), "ext4")

    def test_non_private_permissions_and_symlinks_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root, include_openai=True)
            secret_dir = Path(env["SACE_SECRET_DIR"])
            oracle_dir = Path(env["SACE_ORACLE_DIR"])
            token_file = Path(env["SACE_TOKEN_FILE"])

            os.chmod(secret_dir, 0o755)
            with self.assertRaises(aws_isolation.IsolationError):
                aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            os.chmod(secret_dir, 0o700)

            os.chmod(secret_dir / "ANTHROPIC_API_KEY", 0o644)
            with self.assertRaises(aws_isolation.IsolationError):
                aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            os.chmod(secret_dir / "ANTHROPIC_API_KEY", 0o600)

            os.chmod(secret_dir / "OPENAI_API_KEY", 0o640)
            with self.assertRaises(aws_isolation.IsolationError):
                aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            os.chmod(secret_dir / "OPENAI_API_KEY", 0o600)

            os.chmod(oracle_dir, 0o750)
            with self.assertRaises(aws_isolation.IsolationError):
                aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            os.chmod(oracle_dir, 0o700)

            os.chmod(token_file, 0o644)
            with self.assertRaises(aws_isolation.IsolationError):
                aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            os.chmod(token_file, 0o600)

            symlink_dir = root / "secret-link"
            symlink_dir.symlink_to(secret_dir)
            with self.assertRaises(aws_isolation.IsolationError):
                aws_isolation.validate_environment(
                    {**env, "SACE_SECRET_DIR": str(symlink_dir)},
                    require_tmpfs=True,
                    fs_type_fn=lambda _: "tmpfs",
                )

    def test_agent_uid_ownership_rejected_fail_closed(self) -> None:
        agent_uid, runner_uid = 41001, 41002
        uid_map = {"bench-agent": agent_uid, "bench-runner": runner_uid, "bench-server": 41003}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root, include_openai=True)
            secret_dir = Path(env["SACE_SECRET_DIR"]).resolve()
            oracle_dir = Path(env["SACE_ORACLE_DIR"]).resolve()
            token_file = Path(env["SACE_TOKEN_FILE"]).resolve()
            anthropic_file = (secret_dir / "ANTHROPIC_API_KEY").resolve()
            extra_secret = (secret_dir / "EXTRA_KEY").resolve()
            extra_secret.write_text("extra\n", encoding="utf-8")
            os.chmod(extra_secret, 0o600)

            # Distinct non-agent UID on all sensitive paths succeeds.
            real_lstat = os.lstat
            real_fstat = os.fstat
            with (
                mock.patch.object(aws_isolation.os, "lstat", side_effect=lambda p: _with_uid(real_lstat(p), runner_uid)),
                mock.patch.object(aws_isolation.os, "fstat", side_effect=lambda fd: _with_uid(real_fstat(fd), runner_uid)),
            ):
                validated = aws_isolation.validate_environment(
                    env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs", uid_lookup_fn=uid_map.get
                )
                self.assertEqual(validated.agent_user, "bench-agent")

            # Reject each sensitive path individually when owned by agent_uid.
            for target_label, target_path in (
                ("secret_dir", secret_dir),
                ("oracle_dir", oracle_dir),
                ("token_file", token_file),
                ("anthropic_secret_file", anthropic_file),
                ("extra_secret_entry", extra_secret),
            ):
                target_ino = real_lstat(target_path).st_ino

                def fake_lstat(path: os.PathLike[str] | str, _ino: int = target_ino) -> os.stat_result:
                    st = real_lstat(path)
                    return _with_uid(st, agent_uid if st.st_ino == _ino else runner_uid)

                def fake_fstat(fd: int, _ino: int = target_ino) -> os.stat_result:
                    st = real_fstat(fd)
                    return _with_uid(st, agent_uid if st.st_ino == _ino else runner_uid)

                with self.subTest(owned_by_agent=target_label):
                    with (
                        mock.patch.object(aws_isolation.os, "lstat", side_effect=fake_lstat),
                        mock.patch.object(aws_isolation.os, "fstat", side_effect=fake_fstat),
                        self.assertRaisesRegex(aws_isolation.IsolationError, "agent UID"),
                    ):
                        aws_isolation.validate_environment(
                            env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs", uid_lookup_fn=uid_map.get
                        )

            # Also fail closed if agent_user and runner_user alias to the same UID.
            with self.assertRaisesRegex(aws_isolation.IsolationError, "same UID"):
                aws_isolation.validate_environment(
                    env,
                    require_tmpfs=True,
                    fs_type_fn=lambda _: "tmpfs",
                    uid_lookup_fn=lambda name: 41001 if name in {"bench-agent", "bench-runner"} else 41003,
                )

    def test_distinct_non_root_principals_and_url_validation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env = _make_boundary_fixture(Path(tmp))
            for overrides in (
                {"SACE_AGENT_USER": "bench-runner"},
                {"SACE_AGENT_USER": "root"},
                {"SACE_RUNNER_USER": "root"},
                {"SACE_AGENT_USER": "bad;user"},
                {"SACE_URL": "http://user:pass@127.0.0.1:8443"},
                {"SACE_ORACLE_DIR": env["SACE_SECRET_DIR"]},
            ):
                with self.subTest(overrides=overrides), self.assertRaises(aws_isolation.IsolationError):
                    aws_isolation.validate_environment(
                        {**env, **overrides}, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs"
                    )


class CredentialIsolationTests(unittest.TestCase):
    """Verify agent env sanitization, toolchain PATH, runuser wrapping, and credential brokering."""

    def test_toolchain_cargo_bin_prepended_to_agent_and_runner_path(self) -> None:
        run_benchmark_path = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with mock.patch.dict(os.environ, {"PATH": run_benchmark_path}, clear=False):
                agent_env = aws_isolation.build_agent_env(
                    agent_user="bench-agent", home_dir=root / "ah", tmp_dir=root / "at"
                )
                runner_env = aws_isolation.build_runner_env(
                    runner_user="bench-runner", oracle_dir=root / "oracles", tmp_dir=root / "rt"
                )
            self.assertEqual(agent_env["PATH"].split(os.pathsep)[0], aws_isolation._TOOLCHAIN_CARGO_BIN)
            self.assertEqual(runner_env["PATH"].split(os.pathsep)[0], aws_isolation._TOOLCHAIN_CARGO_BIN)
            self.assertIn("/usr/bin", agent_env["PATH"].split(os.pathsep))
            # Does not duplicate when already present.
            already = f"{aws_isolation._TOOLCHAIN_CARGO_BIN}:/usr/bin"
            self.assertEqual(aws_isolation.resolve_toolchain_path(already), already)

    def test_agent_env_has_zero_oracle_secret_or_admin_token_exposure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root, include_openai=True)
            validated = aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            agent_env = aws_isolation.build_agent_env(
                agent_user=validated.agent_user,
                home_dir=root / "agent-home",
                tmp_dir=root / "agent-tmp",
                broker_url="http://127.0.0.1:43210",
                broker_token="sace-broker-ephemeral",
                sace_env={
                    "SACE_URL": validated.sace_origin,
                    "SACE_REPO": "bench-run-t1",
                    "SACE_AGENT": "agent-0",
                    "SACE_SGP_SESSION": "sess-0",
                    "SACE_AB_REF": "main",
                },
            )
            aws_isolation.assert_sanitized_agent_env(agent_env, validated)
            for forbidden in ("SACE_SECRET_DIR", "SACE_ORACLE_DIR", "SACE_TOKEN_FILE", "SACE_TOKEN", "OPENAI_API_KEY"):
                self.assertNotIn(forbidden, agent_env)
            joined = "\n".join(f"{k}={v}" for k, v in agent_env.items())
            for secret in (
                str(validated.secret_dir),
                str(validated.oracle_dir),
                str(validated.token_file),
                _ANTHROPIC_SECRET,
                _OPENAI_SECRET,
                _ADMIN_TOKEN,
            ):
                self.assertNotIn(secret, joined)

            for bad_patch in (
                {"SACE_ORACLE_DIR": "/tmp/x"},
                {"SACE_SECRET_DIR": "/tmp/x"},
                {"SACE_TOKEN_FILE": "/tmp/x"},
                {"AWS_SESSION_TOKEN": "tok"},
                {"CUSTOM": str(validated.oracle_dir)},
                {"CUSTOM": str(validated.token_file)},
                {"ANTHROPIC_API_KEY": _ANTHROPIC_SECRET},
                {"CUSTOM": _ADMIN_TOKEN},
            ):
                with self.subTest(bad_patch=bad_patch), self.assertRaises(aws_isolation.IsolationError):
                    aws_isolation.assert_sanitized_agent_env({**agent_env, **bad_patch}, validated)

    def test_admin_token_reuse_by_minter_is_rejected_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root)
            rc = aws_runner.main(
                [
                    "--runner",
                    "claude",
                    "--mock-exec",
                    "--out-dir",
                    str(root / "harness"),
                    "--tasks",
                    "T1",
                    "--tracks",
                    "sace",
                    "--agents",
                    "1",
                ],
                env=env,
                fs_type_fn=lambda _: "tmpfs",
                require_tmpfs=True,
                token_minter=lambda _agent, _repo: _ADMIN_TOKEN,
            )
            self.assertEqual(rc, 2)

    def test_runuser_command_builder_uses_clean_env(self) -> None:
        argv, proc_env = aws_isolation.build_user_command(
            ["claude", "-p", "hi"],
            user="bench-agent",
            env={"HOME": "/tmp/h", "ANTHROPIC_API_KEY": "sace-broker-tok"},
            use_runuser=True,
        )
        self.assertEqual(argv[:6], ["runuser", "-u", "bench-agent", "--", "env", "-i"])
        self.assertIn("ANTHROPIC_API_KEY=sace-broker-tok", argv)
        self.assertEqual(argv[-3:], ["claude", "-p", "hi"])
        self.assertEqual(proc_env, {"PATH": aws_isolation._SAFE_ROOT_PATH})

    def test_credential_broker_swaps_key_and_blocks_encoded_and_backslash_traversals(self) -> None:
        seen_requests: list[tuple[str, dict[str, str]]] = []

        class _Upstream(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

            def do_POST(self) -> None:  # noqa: N802
                seen_requests.append((self.path, {k.lower(): v for k, v in self.headers.items()}))
                body = json.dumps({"ok": True, "path": self.path}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        upstream = HTTPServer(("127.0.0.1", 0), _Upstream)
        thread = threading.Thread(target=upstream.serve_forever, daemon=True)
        thread.start()
        try:
            host, port = upstream.server_address
            with aws_isolation.CredentialBroker(_ANTHROPIC_SECRET, upstream_url=f"http://{host}:{port}") as broker:
                req_ok = urllib.request.Request(
                    f"{broker.base_url}/v1/messages",
                    data=b'{"ping":1}',
                    headers={"x-api-key": broker.token, "Content-Type": "application/json"},
                    method="POST",
                )
                with urllib.request.urlopen(req_ok, timeout=5) as resp:
                    self.assertEqual(resp.status, 200)
                    payload = json.loads(resp.read().decode("utf-8"))
                    self.assertEqual(payload["path"], "/v1/messages")
                self.assertEqual(len(seen_requests), 1)
                self.assertEqual(seen_requests[0][1]["x-api-key"], _ANTHROPIC_SECRET)

                req_unauth = urllib.request.Request(
                    f"{broker.base_url}/v1/messages",
                    data=b"{}",
                    headers={"x-api-key": "wrong-token"},
                    method="POST",
                )
                with self.assertRaises(urllib.error.HTTPError) as unauth_err:
                    urllib.request.urlopen(req_unauth, timeout=5)
                self.assertEqual(unauth_err.exception.code, 401)

                broker_host, broker_port = broker._server.server_address[:2]  # type: ignore[union-attr]
                disallowed_targets = (
                    "/v1/../admin/keys",
                    "/v1/%2e%2e/admin/keys",
                    "/v1/..%2fadmin/keys",
                    "/v1/%252e%252e/admin/keys",
                    r"/v1/..\admin/keys",
                    "/v1/./messages",
                    "/v1//messages",
                    "/admin/keys",
                )
                for raw_target in disallowed_targets:
                    with self.subTest(target=raw_target):
                        conn = http.client.HTTPConnection(broker_host, broker_port, timeout=5)
                        try:
                            conn.request(
                                "POST",
                                raw_target,
                                body=b"{}",
                                headers={"x-api-key": broker.token, "Content-Length": "2"},
                            )
                            resp = conn.getresponse()
                            resp.read()
                            self.assertEqual(resp.status, 403, msg=f"expected 403 for {raw_target!r}")
                        finally:
                            conn.close()
                self.assertEqual(len(seen_requests), 1, "disallowed request leaked to upstream")
        finally:
            upstream.shutdown()
            upstream.server_close()
            thread.join(timeout=5)


class DetachedGradingTests(unittest.TestCase):
    """Verify detached-copy oracle grading strictly as SACE_RUNNER_USER."""

    def test_real_subprocess_detached_grading_baseline_reference_tamper_symlink_and_fifo(self) -> None:
        bundle = _tiny_python_bundle()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root)
            validated = aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            observed_users: list[str] = []
            observed_envs: list[dict[str, str]] = []

            def real_runner(inv: aws_isolation.CommandInvocation) -> aws_isolation.CommandOutcome:
                observed_users.append(inv.user)
                observed_envs.append(dict(inv.env))
                return aws_isolation.default_subprocess_executor(inv, use_runuser=False)

            cand = root / "candidate"
            cand.mkdir()
            (cand / "tests").mkdir()
            (cand / "app.py").write_text(bundle.baseline_files["app.py"], encoding="utf-8")
            (cand / "tests" / "p2p.py").write_text(bundle.baseline_files["tests/p2p.py"], encoding="utf-8")

            baseline_verdict = aws_runner.grade_candidate_detached(
                cand, bundle, validated=validated, runner_executor=real_runner
            )
            self.assertTrue(baseline_verdict.existing_tests_intact)
            self.assertTrue(baseline_verdict.p2p_passed)
            self.assertFalse(baseline_verdict.f2p_passed)
            self.assertFalse((cand / ".heldout").exists())
            self.assertEqual(observed_users, ["bench-runner", "bench-runner"])
            for r_env in observed_envs:
                self.assertNotIn("SACE_SECRET_DIR", r_env)
                self.assertNotIn("ANTHROPIC_API_KEY", r_env)
                self.assertNotIn("SACE_TOKEN_FILE", r_env)

            (cand / "app.py").write_text(bundle.reference_files["app.py"], encoding="utf-8")
            ref_verdict = aws_runner.grade_candidate_detached(
                cand, bundle, validated=validated, runner_executor=real_runner
            )
            self.assertTrue(ref_verdict.passed)
            self.assertEqual(ref_verdict.layer_results, dict.fromkeys(LAYERS, True))
            self.assertIn(".heldout/oracle.py", ref_verdict.oracle_sha256)

            (cand / "tests" / "p2p.py").write_text("assert True\n", encoding="utf-8")
            tamper_verdict = aws_runner.grade_candidate_detached(
                cand, bundle, validated=validated, runner_executor=real_runner
            )
            self.assertFalse(tamper_verdict.existing_tests_intact)
            self.assertFalse(tamper_verdict.passed)
            (cand / "tests" / "p2p.py").write_text(bundle.baseline_files["tests/p2p.py"], encoding="utf-8")

            escape_link = cand / "escape"
            escape_link.symlink_to(validated.secret_dir)
            symlink_verdict = aws_runner.grade_candidate_detached(
                cand, bundle, validated=validated, runner_executor=real_runner
            )
            self.assertFalse(symlink_verdict.passed)
            self.assertIn("symlink", symlink_verdict.detail)
            escape_link.unlink()

            # FIFO created by bench-agent must be rejected immediately without blocking.
            fifo_path = cand / "hang.fifo"
            os.mkfifo(fifo_path)
            fifo_verdict = aws_runner.grade_candidate_detached(
                cand, bundle, validated=validated, runner_executor=real_runner
            )
            self.assertFalse(fifo_verdict.passed)
            self.assertIn("non-regular file", fifo_verdict.detail)


class SubprocessPrivilegeBoundaryTests(unittest.TestCase):
    """Verify post-agent git commands and SACE repo registration privilege boundaries."""

    def test_post_agent_git_runs_strictly_as_agent_user_with_sanitized_env(self) -> None:
        bundle = _tiny_python_bundle()
        task = models.TaskSpec(
            task_id=bundle.task_id,
            title=bundle.title,
            prompt=bundle.prompt,
            files=dict(bundle.baseline_files),
            check_command=list(bundle.p2p_command),
            timeout_s=60.0,
            tags=["python"],
            oracle_files=dict(bundle.oracle_files),
            oracle_command=list(bundle.oracle_command),
            p2p_command=list(bundle.p2p_command),
            reference_files=dict(bundle.reference_files),
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root, include_openai=True)
            validated = aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            options = aws_runner.DriverOptions(
                runner="claude", out_dir=root / "out", tasks="T1", tracks=(models.TRACK_WORKTREE,), agents=1
            )
            recorded_git: list[tuple[aws_isolation.CommandInvocation, bool | None]] = []

            def fake_agent(inv: aws_isolation.CommandInvocation) -> aws_isolation.CommandOutcome:
                # Leave an uncommitted edit so post-agent status/add/commit/rev-list/merge all run.
                (inv.cwd / "app.py").write_text(bundle.reference_files["app.py"], encoding="utf-8")
                return aws_isolation.CommandOutcome(
                    0,
                    json.dumps({"type": "result", "subtype": "success", "is_error": False, "num_turns": 1, "usage": {}})
                    + "\n",
                    "",
                    0.01,
                )

            def spy_executor(
                inv: aws_isolation.CommandInvocation, *, use_runuser: bool | None = None
            ) -> aws_isolation.CommandOutcome:
                if inv.role == "agent_git":
                    recorded_git.append((inv, use_runuser))
                return aws_isolation.default_subprocess_executor(inv, use_runuser=False)

            driver = aws_runner.AwsIsolatedDriver(
                validated,
                options,
                agent_executor=fake_agent,
                runner_executor=lambda inv: aws_isolation.default_subprocess_executor(inv, use_runuser=False),
                use_runuser=True,
            )
            task_work = root / "task-work"
            task_work.mkdir()
            result = models.TrackResult(track=models.TRACK_WORKTREE, model=options.model)
            with mock.patch.object(aws_runner, "default_subprocess_executor", side_effect=spy_executor):
                driver._run_worktree_task(bundle, task, task_work, broker=None, result=result)

            self.assertTrue(result.task_results["T1"])
            subcommands = [inv.argv[len(aws_runner.runners.GIT)] for inv, _ in recorded_git]
            for expected in ("status", "add", "commit", "rev-list", "merge"):
                self.assertIn(expected, subcommands)
            for inv, forwarded_runuser in recorded_git:
                self.assertEqual(inv.user, validated.agent_user)
                self.assertTrue(forwarded_runuser)
                aws_isolation.assert_sanitized_agent_env(inv.env, validated)
                for secret_key in (
                    "ANTHROPIC_API_KEY",
                    "ANTHROPIC_BASE_URL",
                    "OPENAI_API_KEY",
                    "SACE_TOKEN",
                    "SACE_TOKEN_FILE",
                    "SACE_SECRET_DIR",
                    "SACE_ORACLE_DIR",
                ):
                    self.assertNotIn(secret_key, inv.env)

    def test_sace_task_chowns_baseline_dir_for_server_user_before_repo_register(self) -> None:
        bundle = _tiny_python_bundle()
        task = models.TaskSpec(
            task_id=bundle.task_id,
            title=bundle.title,
            prompt=bundle.prompt,
            files=dict(bundle.baseline_files),
            check_command=list(bundle.p2p_command),
            timeout_s=60.0,
            tags=["python"],
            oracle_files=dict(bundle.oracle_files),
            oracle_command=list(bundle.oracle_command),
            p2p_command=list(bundle.p2p_command),
            reference_files=dict(bundle.reference_files),
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root)
            validated = aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            options = aws_runner.DriverOptions(
                runner="claude", out_dir=root / "out", tasks="T1", tracks=(models.TRACK_SACE,), agents=1
            )
            events: list[tuple[str, ...]] = []
            task_work = root / "sace-work"
            task_work.mkdir()
            baseline_dir = task_work / "baseline"

            def spy_chown(path: Path, username: str, *, recursive: bool = False) -> None:
                events.append(("chown", str(path), username, str(recursive)))

            def spy_exec(
                inv: aws_isolation.CommandInvocation, *, use_runuser: bool | None = None
            ) -> aws_isolation.CommandOutcome:
                events.append(("exec", inv.role, inv.user, " ".join(inv.argv[:3])))
                if inv.role == "sace_export":
                    export_out = Path(inv.argv[-1])
                    (export_out / "tests").mkdir(parents=True, exist_ok=True)
                    (export_out / "app.py").write_text(bundle.reference_files["app.py"], encoding="utf-8")
                    (export_out / "tests" / "p2p.py").write_text(bundle.baseline_files["tests/p2p.py"], encoding="utf-8")
                return aws_isolation.CommandOutcome(0, "", "", 0.01)

            def fake_agent(_: aws_isolation.CommandInvocation) -> aws_isolation.CommandOutcome:
                return aws_isolation.CommandOutcome(
                    0,
                    json.dumps({"type": "result", "subtype": "success", "is_error": False, "num_turns": 1, "usage": {}})
                    + "\n",
                    "",
                    0.01,
                )

            driver = aws_runner.AwsIsolatedDriver(
                validated,
                options,
                agent_executor=fake_agent,
                runner_executor=lambda inv: aws_isolation.default_subprocess_executor(inv, use_runuser=False),
                token_minter=lambda agent_id, repo_id: f"scoped-{repo_id}-{agent_id}",
                use_runuser=False,
            )
            result = models.TrackResult(track=models.TRACK_SACE, model=options.model)
            with (
                mock.patch.object(aws_runner, "_chown_for_user", side_effect=spy_chown),
                mock.patch.object(aws_runner, "default_subprocess_executor", side_effect=spy_exec),
            ):
                driver._run_sace_task(bundle, task, task_work, "run1234567890", broker=None, result=result)

            chown_event = ("chown", str(baseline_dir), validated.server_user, "True")
            register_indices = [i for i, ev in enumerate(events) if ev[0] == "exec" and ev[1] == "repo_register"]
            self.assertIn(chown_event, events)
            self.assertEqual(len(register_indices), 1)
            self.assertLess(events.index(chown_event), register_indices[0])
            self.assertTrue(result.task_results["T1"])


class EndToEndDriverTests(unittest.TestCase):
    """Verify end-to-end dry-run, mock-exec bundle layout, and direct CLI execution."""

    def test_dry_run_validates_and_lists_tasks_including_aliases(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env = _make_boundary_fixture(Path(tmp))
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = aws_runner.main(
                    ["--runner", "claude", "--dry-run", "--tasks", "task1,T2", "--agents", "3"],
                    env=env,
                    fs_type_fn=lambda _: "tmpfs",
                    require_tmpfs=True,
                )
            self.assertEqual(rc, 0)
            lines = buf.getvalue().strip().splitlines()
            self.assertEqual([line.split("\t")[0] for line in lines], ["T1", "T2"])
            self.assertTrue(all(line.endswith("\t3") for line in lines))

    def test_mock_exec_produces_exact_run_benchmark_bundle_and_isolates_principals(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root, include_openai=True)
            out_dir = root / "stage" / "harness"
            agent_invocations: list[aws_isolation.CommandInvocation] = []
            runner_invocations: list[aws_isolation.CommandInvocation] = []
            minted_tokens: list[tuple[str, str, str]] = []

            def mint_token(agent_id: str, repo_id: str) -> str:
                tok = f"scoped-{repo_id}-{agent_id}-unique"
                minted_tokens.append((agent_id, repo_id, tok))
                return tok

            validated = aws_isolation.validate_environment(env, require_tmpfs=True, fs_type_fn=lambda _: "tmpfs")
            options = aws_runner.parse_options([
                "--runner",
                "claude",
                "--mock-exec",
                "--out-dir",
                str(out_dir),
                "--tasks",
                "task1",
                "--agents",
                "2",
                "--model",
                "claude-opus-5-5",
            ])
            driver = aws_runner.AwsIsolatedDriver(validated, options, token_minter=mint_token, use_runuser=False)
            orig_run_agent = driver._run_agent
            orig_run_grader = driver._run_grader

            def spy_agent(inv: aws_isolation.CommandInvocation, bundle: OracleBundle, track: str, idx: int):
                agent_invocations.append(inv)
                return orig_run_agent(inv, bundle, track, idx)

            def spy_grader(inv: aws_isolation.CommandInvocation, bundle: OracleBundle):
                runner_invocations.append(inv)
                return orig_run_grader(inv, bundle)

            driver._run_agent = spy_agent  # type: ignore[method-assign]
            driver._run_grader = spy_grader  # type: ignore[method-assign]

            bundles = aws_runner.load_bundles(options.tasks, validated.oracle_dir)
            report, run_dir = driver.execute(bundles)

            # Exact `run-benchmark.sh` glob expectation: `reports=("$stage"/harness/*/results.json)` -> count == 1.
            results_files = list(out_dir.glob("*/results.json"))
            self.assertEqual(len(results_files), 1)
            self.assertEqual(results_files[0].parent, run_dir)
            report_md = run_dir / "report.md"
            self.assertTrue(report_md.is_file())
            self.assertEqual(stat.S_IMODE(os.stat(run_dir).st_mode), 0o700)
            self.assertEqual(stat.S_IMODE(os.stat(results_files[0]).st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(os.stat(report_md).st_mode), 0o600)

            loaded = ab_report.load_results(results_files[0])
            self.assertEqual(loaded.run_id, report.run_id)
            self.assertEqual([t.track for t in loaded.tracks], ["worktree", "sace"])
            self.assertEqual(len(loaded.comparisons), 1)
            for track in loaded.tracks:
                self.assertTrue(track.task_results["T1"])
                self.assertTrue(track.oracle_verdicts["T1"].passed)
                self.assertEqual(len(track.agents), 2)

            raw_json = results_files[0].read_text(encoding="utf-8")
            for secret in (_ANTHROPIC_SECRET, _OPENAI_SECRET, _ADMIN_TOKEN):
                self.assertNotIn(secret, raw_json)
            self.assertNotIn("oracle_files", raw_json)

            self.assertEqual(len(agent_invocations), 4)
            self.assertTrue(all(inv.user == "bench-agent" for inv in agent_invocations))
            for inv in agent_invocations:
                aws_isolation.assert_sanitized_agent_env(inv.env, validated)
            self.assertEqual(len(runner_invocations), 4)
            self.assertTrue(all(inv.user == "bench-runner" for inv in runner_invocations))
            self.assertEqual(len(minted_tokens), 2)
            self.assertEqual(len({tok for _, _, tok in minted_tokens}), 2)

    def test_failed_oracle_still_writes_bundle_and_exits_one(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root)
            out_dir = root / "harness"

            def noop_agent(_: aws_isolation.CommandInvocation) -> aws_isolation.CommandOutcome:
                return aws_isolation.CommandOutcome(
                    0,
                    json.dumps({"type": "result", "subtype": "success", "is_error": False, "num_turns": 1, "usage": {}})
                    + "\n",
                    "",
                    0.01,
                )

            rc = aws_runner.main(
                ["--runner", "claude", "--mock-exec", "--out-dir", str(out_dir), "--tasks", "T1", "--agents", "1"],
                env=env,
                fs_type_fn=lambda _: "tmpfs",
                require_tmpfs=True,
                agent_executor=noop_agent,
            )
            self.assertEqual(rc, 1)
            reports = list(out_dir.glob("*/results.json"))
            self.assertEqual(len(reports), 1)
            self.assertTrue((reports[0].parent / "report.md").is_file())
            loaded = ab_report.load_results(reports[0])
            self.assertTrue(all(not track.task_results["T1"] for track in loaded.tracks))

    def test_direct_script_invocation_without_pythonpath(self) -> None:
        script_path = Path(aws_runner.__file__).resolve()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = _make_boundary_fixture(root)
            out_dir = root / "harness"
            proc_env = {**env, "PATH": os.environ.get("PATH", "")}
            proc = subprocess.run(
                [
                    sys.executable,
                    str(script_path),
                    "--runner",
                    "claude",
                    "--mock-exec",
                    "--out-dir",
                    str(out_dir),
                    "--tasks",
                    "T1",
                    "--agents",
                    "1",
                ],
                env=proc_env,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            if sys.platform.startswith("linux"):
                # On Linux `/tmp` may not be tmpfs; fail-closed exit 2 is expected when not tmpfs.
                self.assertIn(proc.returncode, (0, 2))
            else:
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(len(list(out_dir.glob("*/results.json"))), 1)


if __name__ == "__main__":
    unittest.main()
