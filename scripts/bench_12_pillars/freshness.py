"""Binary discovery and stale-binary freshness guards for live benchmark runs."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from collections.abc import Sequence
from pathlib import Path


def find_binary(name: str, explicit: str | None, candidates: Sequence[Path]) -> str:
    """Locate an executable via explicit path, PATH, candidate paths, or ~/.sace/bin."""
    if explicit is not None:
        found = shutil.which(explicit)
        if found:
            return str(Path(found).resolve())
        raise RuntimeError(f"configured {name} executable is unavailable: {explicit}")
    found = shutil.which(name)
    if found:
        return str(Path(found).resolve())
    for path in (*candidates, Path.home() / ".sace" / "bin" / (name + (".exe" if os.name == "nt" else ""))):
        if path.is_file() and os.access(path, os.X_OK):
            return str(path.resolve())
    raise RuntimeError(f"build or configure the {name} executable before live trials")


def server_source_roots(repo_root: Path) -> tuple[Path, ...]:
    """Rust workspace sources affecting sace-server, sgp, and sace-hammer."""
    return (repo_root / "crates", repo_root / "Cargo.toml", repo_root / "Cargo.lock")


def rust_adapter_source_roots(repo_root: Path) -> tuple[Path, ...]:
    """Rust sources affecting the standalone sace-adapter-rs binary."""
    return (
        repo_root / "adapters" / "rs" / "src",
        repo_root / "adapters" / "rs" / "Cargo.toml",
        repo_root / "adapters" / "rs" / "Cargo.lock",
    )


def _is_within(path: Path, parent: Path) -> bool:
    try:
        path.relative_to(parent)
        return True
    except ValueError:
        return False


def _is_source_file(filename: str) -> bool:
    return filename.endswith(".rs") or filename in ("Cargo.toml", "Cargo.lock")


def _allow_stale_env() -> bool:
    return os.environ.get("SACE_BENCH_ALLOW_STALE_BINARIES", "").strip().lower() in ("1", "true", "yes")


def _newest_source_mtime(source_roots: Sequence[Path]) -> tuple[int, Path] | None:
    newest_ns = -1
    newest_path: Path | None = None
    for root in source_roots:
        source = Path(root)
        if source.is_file():
            if not _is_source_file(source.name):
                continue
            try:
                mtime_ns = source.stat().st_mtime_ns
            except OSError:
                continue
            if mtime_ns > newest_ns:
                newest_ns = mtime_ns
                newest_path = source
        elif source.is_dir():
            for dirpath, dirnames, filenames in os.walk(source):
                dirnames[:] = [d for d in dirnames if d not in ("target", ".git", "node_modules")]
                for filename in filenames:
                    if not _is_source_file(filename):
                        continue
                    candidate = Path(dirpath) / filename
                    try:
                        mtime_ns = candidate.stat().st_mtime_ns
                    except OSError:
                        continue
                    if mtime_ns > newest_ns:
                        newest_ns = mtime_ns
                        newest_path = candidate
    return (newest_ns, newest_path) if newest_path is not None else None


def _check_install_manifest(raw_path: Path, resolved: Path, root: Path) -> None:
    if not (root / ".git").exists():
        return
    candidate_dirs: list[Path] = []
    seen_dirs: set[Path] = set()
    for path in (raw_path, resolved):
        if path is raw_path and not (path.exists() or path.is_symlink()):
            continue
        directory = path.parent
        key = directory.resolve()
        if key not in seen_dirs:
            seen_dirs.add(key)
            candidate_dirs.append(directory)
    head_sha: str | None = None
    for directory in candidate_dirs:
        manifest_path = directory / ".sace-install.json"
        if not manifest_path.is_file():
            continue
        try:
            data = json.loads(manifest_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            raise RuntimeError(
                f"unreadable install manifest {manifest_path} for {resolved}: {exc}. "
                "Reinstall with `cargo xtask install --with-adapters` "
                "(or pass --allow-stale-binaries / SACE_BENCH_ALLOW_STALE_BINARIES=1)."
            ) from exc
        installed_sha = data.get("git_sha") if isinstance(data, dict) else None
        if not isinstance(installed_sha, str) or not installed_sha.strip():
            continue
        if head_sha is None:
            proc = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=root,
                capture_output=True, text=True, check=False,
            )
            if proc.returncode != 0:
                return
            head_sha = proc.stdout.strip()
        if head_sha and installed_sha.strip() != head_sha:
            raise RuntimeError(
                f"stale installed binary {resolved}: {manifest_path} records git_sha "
                f"{installed_sha.strip()}, but {root} is at HEAD {head_sha}. "
                "Reinstall with `cargo xtask install --with-adapters` or "
                "`cargo build --release --locked -p sace-server --features hammer --bins` "
                "(or pass --allow-stale-binaries / SACE_BENCH_ALLOW_STALE_BINARIES=1)."
            )


def ensure_fresh_binary(
    binary_path: str | Path,
    repo_root: Path,
    *,
    source_roots: Sequence[Path],
    allow_stale: bool = False,
) -> None:
    """Fail fast when a benchmark binary is older than repo sources or install manifest HEAD."""
    if allow_stale or _allow_stale_env():
        return
    raw_path = Path(binary_path)
    resolved = raw_path.resolve()
    root = Path(repo_root).resolve()
    target_roots = (root / "target", root / "adapters" / "rs" / "target")
    if resolved.is_file() and any(_is_within(resolved, target) for target in target_roots):
        newest = _newest_source_mtime(source_roots)
        if newest is not None:
            newest_ns, newest_path = newest
            if newest_ns > resolved.stat().st_mtime_ns:
                raise RuntimeError(
                    f"stale benchmark binary {resolved}: source file {newest_path} is newer "
                    "than the binary. Rebuild with `cargo xtask install --with-adapters` or "
                    "`cargo build --release --locked -p sace-server --features hammer --bins` "
                    "(or pass --allow-stale-binaries / SACE_BENCH_ALLOW_STALE_BINARIES=1)."
                )
    _check_install_manifest(raw_path, resolved, root)
