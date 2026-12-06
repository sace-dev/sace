"""Unit tests for benchmark binary freshness guards and AWS build script checks."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts.bench_12_pillars import cli, hammer, runners
from scripts.bench_12_pillars.freshness import (
    ensure_fresh_binary,
    rust_adapter_source_roots,
    server_source_roots,
)
from scripts.bench_12_pillars.models import TrackKind


def _init_git_repo(root: Path) -> str:
    subprocess.run(["git", "init", "-q", "-b", "main"], cwd=root, check=True)
    subprocess.run(["git", "config", "user.name", "Bench Test"], cwd=root, check=True)
    subprocess.run(["git", "config", "user.email", "bench@example.invalid"], cwd=root, check=True)
    (root / "README.md").write_text("fixture\n", encoding="utf-8")
    subprocess.run(["git", "add", "-A"], cwd=root, check=True)
    subprocess.run(["git", "commit", "-qm", "seed"], cwd=root, check=True)
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()


def _touch_with_mtime(path: Path, content: str, mtime: float) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    os.utime(path, (mtime, mtime))
    return path


class FreshnessGuardTests(unittest.TestCase):
    """Coverage for stale-binary mtime/manifest checks and AWS script guards."""

    def test_fresh_binary_in_target_passes(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            _touch_with_mtime(repo / "crates" / "sace-server" / "src" / "main.rs", "fn main() {}\n", 1_700_000_000)
            _touch_with_mtime(repo / "Cargo.toml", "[workspace]\n", 1_700_000_000)
            binary = _touch_with_mtime(repo / "target" / "release" / "sace-server", "bin", 1_700_000_060)
            with patch.dict(os.environ, {"SACE_BENCH_ALLOW_STALE_BINARIES": ""}, clear=False):
                runners.ensure_fresh_binary(binary, repo, source_roots=server_source_roots(repo))

    def test_stale_binary_older_than_crate_rs_fails_fast(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            binary = _touch_with_mtime(repo / "target" / "release" / "sace-server", "bin", 1_700_000_000)
            src = _touch_with_mtime(repo / "crates" / "sace-engine" / "src" / "lib.rs", "pub fn x() {}\n", 1_700_000_030)
            with patch.dict(os.environ, {"SACE_BENCH_ALLOW_STALE_BINARIES": ""}, clear=False):
                with self.assertRaises(RuntimeError) as raised:
                    ensure_fresh_binary(binary, repo, source_roots=server_source_roots(repo))
            message = str(raised.exception)
            self.assertIn("sace-server", message)
            self.assertIn(src.name, message)
            self.assertIn("cargo xtask install --with-adapters", message)
            self.assertIn("--features hammer --bins", message)

    def test_stale_rust_adapter_binary_fails_fast(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            binary = _touch_with_mtime(
                repo / "adapters" / "rs" / "target" / "release" / "sace-adapter-rs", "bin", 1_700_000_000,
            )
            _touch_with_mtime(repo / "adapters" / "rs" / "src" / "main.rs", "fn main() {}\n", 1_700_000_020)
            with patch.dict(os.environ, {"SACE_BENCH_ALLOW_STALE_BINARIES": ""}, clear=False):
                with self.assertRaisesRegex(RuntimeError, "sace-adapter-rs"):
                    ensure_fresh_binary(binary, repo, source_roots=rust_adapter_source_roots(repo))

    def test_allow_stale_flag_and_env_bypass_check(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            binary = _touch_with_mtime(repo / "target" / "release" / "sace-hammer", "bin", 1_700_000_000)
            _touch_with_mtime(repo / "crates" / "sace-server" / "src" / "hammer.rs", "// edit\n", 1_700_000_050)
            with patch.dict(os.environ, {"SACE_BENCH_ALLOW_STALE_BINARIES": ""}, clear=False):
                ensure_fresh_binary(binary, repo, source_roots=server_source_roots(repo), allow_stale=True)
            with patch.dict(os.environ, {"SACE_BENCH_ALLOW_STALE_BINARIES": "1"}, clear=False):
                ensure_fresh_binary(binary, repo, source_roots=server_source_roots(repo), allow_stale=False)

    def test_install_manifest_git_sha_mismatch_and_match(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            repo = root / "repo"
            repo.mkdir()
            head_sha = _init_git_repo(repo)
            install_dir = root / "installed"
            binary = _touch_with_mtime(install_dir / "sgp", "bin", 1_700_000_000)
            manifest = install_dir / ".sace-install.json"

            manifest.write_text(json.dumps({"git_sha": head_sha}), encoding="utf-8")
            with patch.dict(os.environ, {"SACE_BENCH_ALLOW_STALE_BINARIES": ""}, clear=False):
                ensure_fresh_binary(binary, repo, source_roots=server_source_roots(repo))

            manifest.write_text(json.dumps({"git_sha": "0" * 40}), encoding="utf-8")
            with patch.dict(os.environ, {"SACE_BENCH_ALLOW_STALE_BINARIES": ""}, clear=False):
                with self.assertRaises(RuntimeError) as raised:
                    ensure_fresh_binary(binary, repo, source_roots=server_source_roots(repo))
                self.assertIn("0" * 40, str(raised.exception))
                self.assertIn(head_sha, str(raised.exception))
                self.assertIn("cargo xtask install --with-adapters", str(raised.exception))
                ensure_fresh_binary(binary, repo, source_roots=server_source_roots(repo), allow_stale=True)

    def test_boot_sace_checks_server_sgp_and_rust_adapter_freshness(self):
        with tempfile.TemporaryDirectory() as directory:
            workspace = Path(directory) / "repo"
            workspace.mkdir()
            checked = []

            def record(binary_path, repo_root, *, source_roots, allow_stale=False):
                checked.append((binary_path, allow_stale))

            def fake_binary(name, explicit, candidates):
                return f"/fake/{name}"

            with (
                patch.object(runners, "_binary", side_effect=fake_binary),
                patch.object(runners, "ensure_fresh_binary", side_effect=record),
                patch.object(runners, "run_process", side_effect=RuntimeError("stop after freshness")),
            ):
                with self.assertRaisesRegex(RuntimeError, "stop after freshness"):
                    with runners.boot_sace(workspace, TrackKind.SACE_SGP, {}, allow_stale=True):
                        pass
            self.assertEqual(
                checked,
                [("/fake/sace-server", True), ("/fake/sgp", True), ("/fake/sace-adapter-rs", True)],
            )

    def test_run_hammer_checks_freshness_only_in_live_mode(self):
        with patch.object(runners, "ensure_fresh_binary", side_effect=AssertionError("should not run in mock")):
            mock_row = hammer.run_hammer(5, mock=True)
            self.assertTrue(mock_row["synthetic"])

        checked = []

        def fail_fresh(binary_path, repo_root, *, source_roots, allow_stale=False):
            checked.append((binary_path, allow_stale))
            raise RuntimeError("stale hammer binary")

        with (
            patch.object(runners, "_binary", return_value="/fake/sace-hammer"),
            patch.object(runners, "ensure_fresh_binary", side_effect=fail_fresh),
        ):
            with self.assertRaisesRegex(RuntimeError, "stale hammer binary"):
                hammer.run_hammer(5, mock=False, allow_stale=False)
        self.assertEqual(checked, [("/fake/sace-hammer", False)])

    def test_cli_parses_allow_stale_binaries_and_propagates_to_hammer(self):
        parser = cli.build_parser()
        default_opts = parser.parse_args([])
        self.assertFalse(default_opts.allow_stale_binaries)
        allow_opts = parser.parse_args(["--allow-stale-binaries"])
        self.assertTrue(allow_opts.allow_stale_binaries)
        with patch.object(cli, "run_hammer_suite", return_value=[]) as mocked:
            cli._run_hammer(allow_opts, (5,))
        self.assertTrue(mocked.call_args.kwargs["allow_stale"])

    def test_run_aws_bench_builds_hammer_feature_and_checks_sgp(self):
        script = (Path(__file__).resolve().parent / "run_aws_bench.sh").read_text(encoding="utf-8")
        self.assertIn("cargo build --release --locked -p sace-server --features hammer --bins", script)
        self.assertIn('SGP_BIN="$ROOT/target/release/sgp"', script)
        self.assertIn('"$SGP_BIN"', script)


if __name__ == "__main__":
    unittest.main()
