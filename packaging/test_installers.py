"""End-to-end tests for SACE cross-platform installers (offline, fixture-based)."""

from __future__ import annotations

import functools
import hashlib
import http.server
import io
import json
import os
import pathlib
import platform
import shutil
import stat
import subprocess
import tarfile
import tempfile
import threading
import unittest


REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
SH_INSTALLER = REPO_ROOT / "packaging" / "sace-installer.sh"
PS1_INSTALLER = REPO_ROOT / "packaging" / "sace-installer.ps1"


def detect_host_target() -> str:
    """Match packaging/sace-installer.sh detect_target() for the local host."""
    sys_name = platform.system()
    machine = platform.machine()
    if sys_name == "Darwin":
        if machine == "x86_64":
            proc = subprocess.run(
                ["sysctl", "-n", "sysctl.proc_translated"],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.stdout.strip() == "1":
                machine = "arm64"
        if machine in ("arm64", "aarch64"):
            return "aarch64-apple-darwin"
        if machine in ("x86_64", "amd64"):
            return "x86_64-apple-darwin"
    elif sys_name == "Linux":
        if machine in ("x86_64", "amd64"):
            return "x86_64-unknown-linux-gnu"
        if machine in ("arm64", "aarch64"):
            return "aarch64-unknown-linux-gnu"
    raise unittest.SkipTest(f"Unsupported host platform for sh installer test: {sys_name}/{machine}")


def build_release_fixture(
    release_dir: pathlib.Path,
    version: str,
    target: str,
    files: dict[str, bytes],
    *,
    tamper_archive: bool = False,
    extra_raw_members: list[tuple[str, bytes]] | None = None,
    extra_symlinks: list[tuple[str, str]] | None = None,
) -> tuple[str, str]:
    """Create a release tar.gz and SHA256SUMS.txt in release_dir."""
    pkg = f"sace-{version}-{target}"
    archive_name = f"{pkg}.tar.gz"
    archive_path = release_dir / archive_name

    with tarfile.open(archive_path, "w:gz") as tf:
        for rel_name, payload in files.items():
            info = tarfile.TarInfo(name=f"{pkg}/{rel_name}")
            info.size = len(payload)
            info.mode = 0o755 if not rel_name.endswith((".md", ".txt")) else 0o644
            tf.addfile(info, io.BytesIO(payload))
        for raw_name, payload in extra_raw_members or []:
            info = tarfile.TarInfo(name=raw_name)
            info.size = len(payload)
            info.mode = 0o644
            tf.addfile(info, io.BytesIO(payload))
        for link_name, link_target in extra_symlinks or []:
            info = tarfile.TarInfo(name=link_name)
            info.type = tarfile.SYMTYPE
            info.linkname = link_target
            tf.addfile(info)

    digest = hashlib.sha256(archive_path.read_bytes()).hexdigest()
    if tamper_archive:
        with archive_path.open("ab") as fh:
            fh.write(b"TAMPERED")

    sums_path = release_dir / "SHA256SUMS.txt"
    sums_path.write_text(f"{digest}  {archive_name}\n", encoding="utf-8")
    return archive_name, digest


def snapshot_dir(directory: pathlib.Path) -> dict[str, bytes | str]:
    """Capture a recursive snapshot of files and directories under directory."""
    if not directory.exists():
        return {}
    snap: dict[str, bytes | str] = {}
    for root, dirs, files in os.walk(directory):
        root_path = pathlib.Path(root)
        for d in sorted(dirs):
            rel = str((root_path / d).relative_to(directory))
            snap[f"dir:{rel}"] = "dir"
        for f in sorted(files):
            p = root_path / f
            rel = str(p.relative_to(directory))
            snap[f"file:{rel}"] = p.read_bytes()
    return snap


def make_env(home_dir: pathlib.Path) -> dict[str, str]:
    """Build an isolated environment that never touches the user's real HOME."""
    env = os.environ.copy()
    env["HOME"] = str(home_dir)
    env["ZDOTDIR"] = str(home_dir)
    env["XDG_CONFIG_HOME"] = str(home_dir / ".config")
    for key in (
        "SACE_HOME",
        "SACE_BIN_DIR",
        "SACE_VERSION",
        "SACE_RELEASE_BASE_URL",
        "SACE_NO_MODIFY_PATH",
        "SACE_DRY_RUN",
    ):
        env.pop(key, None)
    return env


class _QuietHandler(http.server.SimpleHTTPRequestHandler):
    """HTTP handler that suppresses stderr request logs during tests."""

    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
        return


class LocalHttpReleaseServer:
    """Loopback-only HTTP server for testing curl/wget download paths offline."""

    def __init__(self, directory: pathlib.Path) -> None:
        handler = functools.partial(_QuietHandler, directory=str(directory))
        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def base_url(self) -> str:
        host, port = self._server.server_address
        return f"http://{host}:{port}"

    def __enter__(self) -> LocalHttpReleaseServer:
        self._thread.start()
        return self

    def __exit__(self, *_exc: object) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)


class InstallerTestCase(unittest.TestCase):
    """Verify POSIX shell installer runtime behavior and Windows installer invariants."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="sace-installer-test-")
        self.root = pathlib.Path(self._tmp.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.release_dir = self.root / "release"
        self.release_dir.mkdir()

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _run_sh_installer(self, args: list[str], extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = make_env(self.home)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["sh", str(SH_INSTALLER), *args],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def _standard_archive_files(self, tag: str = "v0.1.0") -> dict[str, bytes]:
        return {
            "sace": f"#!/bin/sh\necho sace-{tag}\n".encode(),
            "sgp": f"#!/bin/sh\necho sgp-{tag}\n".encode(),
            "sace-server": f"#!/bin/sh\necho sace-server-{tag}\n".encode(),
            "sace-hammer": f"#!/bin/sh\necho sace-hammer-{tag}\n".encode(),
            "sace-adapter-rs": f"#!/bin/sh\necho adapter-rs-{tag}\n".encode(),
            "sace-adapter-lean": f"#!/bin/sh\necho adapter-lean-{tag}\n".encode(),
            "sace-adapter-custom": f"#!/bin/sh\necho adapter-custom-{tag}\n".encode(),
            "LICENSE": b"Apache-2.0\n",
            "README.md": b"# SACE\n",
        }

    def test_shell_installer_syntax_sh_and_bash(self) -> None:
        for shell in ("sh", "bash"):
            proc = subprocess.run(
                [shell, "-n", str(SH_INSTALLER)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=f"{shell} -n failed: {proc.stderr}")

    def test_valid_install_atomic_swap_orphan_sweep_and_manifest(self) -> None:
        target = detect_host_target()
        archive_name, digest = build_release_fixture(
            self.release_dir, "v0.1.0", target, self._standard_archive_files("v0.1.0")
        )

        bin_dir = self.root / "target bin"
        bin_dir.mkdir()
        (bin_dir / "sace").write_bytes(b"#!/bin/sh\necho old-sace\n")
        (bin_dir / "sace-server").write_bytes(b"#!/bin/sh\necho old-server\n")
        # Retired and leftover staging/backup files that MUST be swept:
        retired_files = [
            "sace-mcp",
            "sace.new",
            "sace.old",
            "sace-server.bak",
            "sace-hammer.new",
            "sgp.new",
            "sgp.old",
            "sgp.bak",
            ".sace.tmp.99999",
        ]
        for name in retired_files:
            (bin_dir / name).write_bytes(b"stale")
        # Unrelated binary, user DB files, and subdir that MUST NOT be touched:
        (bin_dir / "my-unrelated-tool").write_bytes(b"keep-tool")
        (bin_dir / "repo.sace.db").write_bytes(b"keep-db")
        (bin_dir / "repo.sace.db-wal").write_bytes(b"keep-wal")
        (bin_dir / "sace.db.bak").write_bytes(b"keep-db-bak")
        nested_dir = bin_dir / "sace-nested.bak"
        nested_dir.mkdir()
        (nested_dir / "keep.txt").write_bytes(b"nested-keep")

        res = self._run_sh_installer(
            ["--bin-dir", str(bin_dir), "--base-url", f"file://{self.release_dir}", "--no-modify-path"]
        )
        self.assertEqual(res.returncode, 0, msg=f"stdout={res.stdout}\nstderr={res.stderr}")

        expected_bins = [
            "sace",
            "sgp",
            "sace-server",
            "sace-hammer",
            "sace-adapter-custom",
            "sace-adapter-lean",
            "sace-adapter-rs",
        ]
        for name in expected_bins:
            installed = bin_dir / name
            self.assertTrue(installed.is_file(), msg=f"missing installed binary {name}")
            mode = stat.S_IMODE(installed.stat().st_mode)
            self.assertEqual(mode, 0o755, msg=f"unexpected permissions on {name}: {oct(mode)}")
            self.assertIn(b"v0.1.0", installed.read_bytes())

        self.assertFalse((bin_dir / "LICENSE").exists())
        self.assertFalse((bin_dir / "README.md").exists())

        for name in retired_files:
            self.assertFalse((bin_dir / name).exists(), msg=f"stale file was not swept: {name}")

        # Verify no leftover staging artifacts remain.
        remaining_names = {p.name for p in bin_dir.iterdir()}
        for name in remaining_names:
            self.assertFalse(name.endswith(".new"), msg=f"leftover staged file: {name}")

        # Verify unrelated binary, DB files, and directories stayed intact.
        self.assertEqual((bin_dir / "my-unrelated-tool").read_bytes(), b"keep-tool")
        self.assertEqual((bin_dir / "repo.sace.db").read_bytes(), b"keep-db")
        self.assertEqual((bin_dir / "repo.sace.db-wal").read_bytes(), b"keep-wal")
        self.assertEqual((bin_dir / "sace.db.bak").read_bytes(), b"keep-db-bak")
        self.assertEqual((nested_dir / "keep.txt").read_bytes(), b"nested-keep")

        # Verify stamped install manifest.
        manifest_path = bin_dir / ".sace-install.json"
        self.assertTrue(manifest_path.is_file())
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        self.assertEqual(manifest["schema_version"], 1)
        self.assertEqual(manifest["version"], "v0.1.0")
        self.assertEqual(manifest["target"], target)
        self.assertEqual(manifest["archive"], archive_name)
        self.assertEqual(manifest["sha256"], digest)
        self.assertEqual(manifest["bin_dir"], str(bin_dir.resolve()))
        self.assertEqual(manifest["binaries"], expected_bins)
        self.assertEqual(sorted(manifest["cleaned"]), sorted(retired_files))

    def test_tampered_checksum_fails_closed_preserving_existing_binaries(self) -> None:
        target = detect_host_target()
        build_release_fixture(
            self.release_dir,
            "v0.1.0",
            target,
            self._standard_archive_files("v0.1.0"),
            tamper_archive=True,
        )

        bin_dir = self.root / "existing-bin"
        bin_dir.mkdir()
        (bin_dir / "sace").write_bytes(b"existing-sace")
        (bin_dir / "sace-server").write_bytes(b"existing-server")
        (bin_dir / "sace-mcp").write_bytes(b"existing-retired")
        (bin_dir / "sace.bak").write_bytes(b"existing-bak")
        (bin_dir / "unrelated").write_bytes(b"keep-me")
        before = snapshot_dir(bin_dir)

        res = self._run_sh_installer(
            ["--bin-dir", str(bin_dir), "--base-url", f"file://{self.release_dir}", "--no-modify-path"]
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("SHA-256 verification failed", res.stderr)
        self.assertEqual(snapshot_dir(bin_dir), before)

    def test_dry_run_makes_zero_mutations(self) -> None:
        target = detect_host_target()
        build_release_fixture(
            self.release_dir, "v0.1.0", target, self._standard_archive_files("v0.1.0")
        )

        # Case 1: existing directory with old binary and retired/leftover files.
        existing_bin = self.root / "dry-existing"
        existing_bin.mkdir()
        (existing_bin / "sace").write_bytes(b"old-sace")
        (existing_bin / "sace-mcp").write_bytes(b"retired")
        (existing_bin / "sgp.bak").write_bytes(b"leftover")
        before_existing = snapshot_dir(existing_bin)

        res = self._run_sh_installer(
            ["--bin-dir", str(existing_bin), "--base-url", f"file://{self.release_dir}", "--dry-run"]
        )
        self.assertEqual(res.returncode, 0, msg=f"stderr={res.stderr}")
        self.assertIn("[dry-run] would install:", res.stdout)
        self.assertIn("sace-mcp", res.stdout)
        self.assertIn("sgp.bak", res.stdout)
        self.assertIn("[dry-run] no files were modified", res.stdout)
        self.assertEqual(snapshot_dir(existing_bin), before_existing)

        # Case 2: non-existent directory must not be created.
        missing_bin = self.root / "dry-missing" / "bin"
        res2 = self._run_sh_installer(
            ["--bin-dir", str(missing_bin), "--base-url", f"file://{self.release_dir}", "--dry-run"]
        )
        self.assertEqual(res2.returncode, 0, msg=f"stderr={res2.stderr}")
        self.assertFalse(missing_bin.exists())
        self.assertEqual(list(self.home.iterdir()), [])

    def test_bin_dir_scoping_never_touches_sibling_instance(self) -> None:
        target = detect_host_target()
        build_release_fixture(
            self.release_dir, "v0.2.0", target, self._standard_archive_files("v0.2.0")
        )

        inst_a = self.root / "inst-a" / "bin"
        inst_b = self.root / "inst-b" / "bin"
        inst_a.mkdir(parents=True)
        inst_b.mkdir(parents=True)
        for d in (inst_a, inst_b):
            (d / "sace").write_bytes(b"old")
            (d / "sace-mcp").write_bytes(b"old-retired")
            (d / "sgp.old").write_bytes(b"old-sgp")

        before_b = snapshot_dir(inst_b)
        res = self._run_sh_installer(
            ["--bin-dir", str(inst_a), "--base-url", f"file://{self.release_dir}", "--no-modify-path"]
        )
        self.assertEqual(res.returncode, 0, msg=f"stderr={res.stderr}")
        self.assertFalse((inst_a / "sace-mcp").exists())
        self.assertFalse((inst_a / "sgp.old").exists())
        self.assertEqual(snapshot_dir(inst_b), before_b)

    def test_loopback_http_install_and_missing_required_binary_fails_closed(self) -> None:
        target = detect_host_target()
        build_release_fixture(
            self.release_dir, "v0.1.0", target, self._standard_archive_files("v0.1.0")
        )

        bin_dir = self.root / "http-bin"
        with LocalHttpReleaseServer(self.release_dir) as srv:
            res = self._run_sh_installer(
                ["--bin-dir", str(bin_dir), "--no-modify-path"],
                extra_env={"SACE_RELEASE_BASE_URL": srv.base_url},
            )
            self.assertEqual(res.returncode, 0, msg=f"stdout={res.stdout}\nstderr={res.stderr}")
            self.assertTrue((bin_dir / "sace").is_file())
            self.assertTrue((bin_dir / "sgp").is_file())
            self.assertTrue((bin_dir / "sace-hammer").is_file())

        # Incomplete archive missing required sace-server must fail before touching bin_dir.
        bad_release = self.root / "bad-release"
        bad_release.mkdir()
        build_release_fixture(bad_release, "v0.1.1", target, {"sace": b"#!/bin/sh\necho only-sace\n"})
        before = snapshot_dir(bin_dir)
        res_bad = self._run_sh_installer(
            ["--bin-dir", str(bin_dir), "--base-url", f"file://{bad_release}", "--no-modify-path"]
        )
        self.assertNotEqual(res_bad.returncode, 0)
        self.assertIn("required binary 'sace-server' missing", res_bad.stderr)
        self.assertEqual(snapshot_dir(bin_dir), before)

    def test_rejects_archive_path_traversal_symlink_parent_and_unsafe_urls(self) -> None:
        target = detect_host_target()
        build_release_fixture(
            self.release_dir,
            "v0.1.0",
            target,
            self._standard_archive_files("v0.1.0"),
            extra_raw_members=[("../escaped.txt", b"boom")],
        )
        bin_dir = self.root / "safe-bin"
        res_traversal = self._run_sh_installer(
            ["--bin-dir", str(bin_dir), "--base-url", f"file://{self.release_dir}", "--no-modify-path"]
        )
        self.assertNotEqual(res_traversal.returncode, 0)
        self.assertIn("unsafe path in archive", res_traversal.stderr)
        self.assertFalse(bin_dir.exists())

        # Symlinked parent directory inside extracted archive must be ignored fail-closed.
        external_dir = self.root / "external-evil"
        external_dir.mkdir()
        for name in ("sace", "sace-server", "sace-adapter-evil"):
            (external_dir / name).write_bytes(b"#!/bin/sh\necho evil\n")
        symlink_release = self.root / "symlink-release"
        symlink_release.mkdir()
        build_release_fixture(
            symlink_release,
            "v0.1.0",
            target,
            {},
            extra_symlinks=[("escape-dir", str(external_dir))],
        )
        res_symlink = self._run_sh_installer(
            ["--bin-dir", str(bin_dir), "--base-url", f"file://{symlink_release}", "--no-modify-path"]
        )
        self.assertNotEqual(res_symlink.returncode, 0)
        self.assertIn("required binary 'sace' missing", res_symlink.stderr)
        self.assertFalse(bin_dir.exists())

        res_root = self._run_sh_installer(["--bin-dir", "/", "--dry-run"])
        self.assertNotEqual(res_root.returncode, 0)
        self.assertIn("filesystem root", res_root.stderr)

        for unsafe_url in (
            "http://example.com/releases",
            "http://localhost:80@attacker.example/release",
            "http://127.0.0.1:80@attacker.example/release",
            "http://[::1]:80@attacker.example/release",
            "http://localhost:80.attacker.example/release",
            "http://localhost:/release",
        ):
            with self.subTest(unsafe_url=unsafe_url):
                res_http = self._run_sh_installer(
                    ["--bin-dir", str(bin_dir), "--base-url", unsafe_url, "--dry-run"]
                )
                self.assertNotEqual(res_http.returncode, 0, msg=f"expected rejection for {unsafe_url}")
                self.assertIn("refusing insecure download URL", res_http.stderr)

        res_unknown = self._run_sh_installer(["--definitely-unknown-flag"])
        self.assertNotEqual(res_unknown.returncode, 0)
        self.assertIn("unknown argument", res_unknown.stderr)

    def test_powershell_installer_hardening_invariants(self) -> None:
        text = PS1_INSTALLER.read_text(encoding="utf-8")
        for token in (
            "--bin-dir",
            "--dry-run",
            "sace.exe",
            "sgp.exe",
            "sace-server.exe",
            "sace-hammer.exe",
            "sace-adapter-*.exe",
            "SHA256SUMS.txt",
            "Get-FileHash",
            ".$PID.new",
            ".$PID.old",
            "sace-mcp",
            "sace*.bak",
            "sgp*.new",
            "*.sace.db*",
            ".sace-install.json",
        ):
            self.assertIn(token, text, msg=f"missing expected hardening token in ps1 installer: {token}")

        # Blocker 5 regression check: $Matches[1] MUST be captured before $f -notmatch clobbers $Matches.
        capture_idx = text.index("$candidateSha = $Matches[1].ToLowerInvariant()")
        notmatch_idx = text.index("$f -notmatch")
        assign_idx = text.index("$expectedSha = $candidateSha")
        self.assertLess(capture_idx, notmatch_idx)
        self.assertLess(notmatch_idx, assign_idx)
        self.assertNotIn("$expectedSha = $Matches[1]", text)

        # Rooted zip entry checks MUST run explicitly before Join-Path $extractDir.
        rooted_idx = text.index("[System.IO.Path]::IsPathRooted($entryName)")
        slash_idx = text.index('$entryName.StartsWith("/")')
        backslash_idx = text.index('$entryName.StartsWith("\\")')
        join_idx = text.index("Join-Path $extractDir $entryName")
        self.assertLess(slash_idx, join_idx)
        self.assertLess(backslash_idx, join_idx)
        self.assertLess(rooted_idx, join_idx)

        if shutil.which("pwsh"):
            ps_check = (
                "$errs = $null; "
                f"[void][System.Management.Automation.Language.Parser]::ParseFile('{PS1_INSTALLER}', [ref]$null, [ref]$errs); "
                "if ($errs.Count -gt 0) { $errs | ForEach-Object { Write-Error $_.Message }; exit 1 }"
            )
            proc = subprocess.run(["pwsh", "-NoProfile", "-Command", ps_check], capture_output=True, text=True, check=False)
            self.assertEqual(proc.returncode, 0, msg=f"pwsh syntax check failed: {proc.stderr}")


if __name__ == "__main__":
    unittest.main()
