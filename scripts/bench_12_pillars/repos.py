"""Prepare pinned upstreams once and copy their offline fixtures for each trial."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path

from .models import RepoKind
import sys

@dataclass(frozen=True)
class RepoSpec:
    url: str
    tag: str
    revision: str
    test_command: tuple[str, ...]
    # The SACE track's sace.toml: written into that track's own fixture copy before import,
    # never into the cache or the worktree track's copy.
    sace_config: str = ""


# hono@v4.10.6 pins an early pre-release @typescript/native-preview whose `tsgo`
# reports 124 errors on untouched upstream hono and can hang for a minute per
# check, while the project's own `tsc` and `vitest` pass in seconds. Every
# worktree-track check runs `./node_modules/.bin/tsc`, so the SACE track selects
# the same compiler through configuration instead of mutating node_modules.
HONO_SACE_CONFIG = '[adapters.typescript]\nchecker = "tsc"\n'

REPOS = {
    RepoKind.AXUM: RepoSpec(
        "https://github.com/tokio-rs/axum.git", "axum-v0.8.6",
        "c1bb9c3e90625fb8de4f9c9750f669cb4edac3df",
        ("cargo", "test", "--offline", "--locked", "-p", "axum", "--lib"),
    ),
    RepoKind.HONO: RepoSpec(
        "https://github.com/honojs/hono.git", "v4.10.6",
        "4960c063938763a9344c554286e72dcd2545b751", ("npm", "test"),
        sace_config=HONO_SACE_CONFIG,
    ),
}

def _run(command: tuple[str, ...], cwd: Path, env: dict[str, str]) -> str:
    proc = subprocess.run(
        command, cwd=cwd, env=env, check=False, text=True,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=1800,
    )
    if proc.returncode:
        raise RuntimeError(f"{command[0]} {command[1]} exited {proc.returncode}\n{proc.stdout[-4000:]}")
    return proc.stdout.strip()

def _cache_path(repo: RepoKind, cache_dir: Path) -> Path:
    return cache_dir.resolve() / f"{repo.value}-{REPOS[repo].tag}"

def offline_env(repo: RepoKind, cache_dir: Path) -> dict[str, str]:
    cache = _cache_path(repo, cache_dir)
    env = dict(os.environ, CARGO_NET_OFFLINE="true", npm_config_offline="true", CI="true")
    env.pop("CARGO_TARGET_DIR", None)
    if repo is RepoKind.AXUM:
        env["CARGO_HOME"] = str(cache / "cargo-home")
    return env

def _install_hono(source: Path, env: dict[str, str]) -> None:
    manifest = json.loads((source / "package.json").read_text(encoding="utf-8"))
    manager = manifest.get("packageManager", "")
    if (source / "package-lock.json").is_file():
        command = ("npm", "ci", "--no-audit", "--no-fund")
    elif (source / "pnpm-lock.yaml").is_file() and manager.startswith("pnpm@"):
        command = ("npm", "exec", "--yes", f"--package={manager}", "--",
                   "pnpm", "install", "--frozen-lockfile")
    elif any((source / name).is_file() for name in ("bun.lock", "bun.lockb")) and manager.startswith("bun@"):
        command = ("npm", "exec", "--yes", f"--package={manager}", "--",
                   "bun", "install", "--frozen-lockfile")
    else:
        raise RuntimeError("Hono checkout has no supported dependency lockfile")
    _run(command, source, env)

def _verify_cache(cache: Path, expected: str) -> Path:
    marker = cache / "revision"
    source = cache / "source"
    if not marker.is_file() or not (source / ".git").is_dir():
        raise RuntimeError(f"repository cache missing at {cache}; use --prepare-repos")
    recorded = marker.read_text(encoding="utf-8").strip()
    head = _run(("git", "rev-parse", "HEAD"), source, dict(os.environ))
    if recorded != expected or head != expected:
        raise RuntimeError(f"repository cache revision changed at {cache}")
    return source



OPENSSL_HINT = (
    "OpenSSL development headers are missing (`pkg-config --exists openssl` failed). "
    "SACE validates axum commits with `cargo check` over the whole workspace, whose "
    "examples build openssl-sys, so every axum SACE trial that commits (P1, P3A, P8, ...) "
    "would fail minutes into the run. Install them first, "
    "e.g. `sudo apt-get install -y libssl-dev pkg-config` (Debian/Ubuntu) or "
    "`sudo dnf install -y openssl-devel pkgconf-pkg-config` (Amazon Linux/Fedora)."
)



def openssl_dev_available(runner=subprocess.run) -> bool:
    """True when pkg-config can locate the OpenSSL development package."""
    try:
        probe = runner(("pkg-config", "--exists", "openssl"), check=False,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30)
    except (OSError, subprocess.SubprocessError):
        return False
    return probe.returncode == 0



def check_axum_openssl(runner=subprocess.run, stream=None) -> bool:
    """Warn loudly, before any trial starts, when axum's OpenSSL build dependency is missing."""
    if openssl_dev_available(runner):
        return True
    print(f"warning: {OPENSSL_HINT}", file=stream or sys.stderr)
    return False

def prepare_offline_cache(repo: RepoKind, cache_dir: Path) -> Path:
    """Install with the network enabled, then verify the benchmark test offline."""
    repo = RepoKind(repo)
    cache = _cache_path(repo, cache_dir)
    spec = REPOS[repo]
    if repo is RepoKind.AXUM:
        check_axum_openssl()
    if cache.exists():
        return _verify_cache(cache, spec.revision)
    cache.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=f".{repo.value}-", dir=cache.parent) as temporary:
        staged = Path(temporary) / "cache"
        staged.mkdir()
        source = staged / "source"
        env = offline_env(repo, cache_dir)
        env.update(CARGO_NET_OFFLINE="false", npm_config_offline="false")
        _run(("git", "clone", "--depth=1", "--single-branch", "--branch", spec.tag,
              spec.url, str(source)), staged, env)
        head = _run(("git", "rev-parse", "HEAD"), source, env)
        if head != spec.revision:
            raise RuntimeError(f"{repo.value} tag {spec.tag} resolved to {head}, expected {spec.revision}")
        _run(("git", "remote", "remove", "origin"), source, env)
        if repo is RepoKind.AXUM:
            env["CARGO_HOME"] = str(staged / "cargo-home")
            env["CARGO_TARGET_DIR"] = str(Path(temporary) / "target")
            _run(("cargo", "fetch"), source, env)
        else:
            _install_hono(source, env)
        _run(spec.test_command, source, dict(env, CARGO_NET_OFFLINE="true", npm_config_offline="true"))
        (staged / "revision").write_text(head + "\n", encoding="utf-8")
        try:
            staged.rename(cache)
        except OSError:
            if not cache.exists():
                raise
    return _verify_cache(cache, spec.revision)

def copy_offline_repo(repo: RepoKind, cache_dir: Path, destination: Path) -> Path:
    """Create a fresh, writable fixture without consulting a network remote."""
    source = _verify_cache(_cache_path(repo, cache_dir), REPOS[repo].revision)
    shutil.copytree(source, destination, symlinks=True)
    return destination
