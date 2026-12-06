#!/usr/bin/env python3
"""Isolated Wave 5 AWS benchmark coordinator for SACE A/B evaluations (Issue #354).

Invoked by `scripts/ab_eval/infra/aws/scripts/run-benchmark.sh`:
  - Validates tmpfs secret hygiene (`SACE_SECRET_DIR` 0700, secret files 0600) and host contract.
  - Runs model-driven agents strictly as `SACE_AGENT_USER` with sanitized env & loopback broker.
  - Grades detached copies strictly as `SACE_RUNNER_USER` with held-out oracles.
  - Writes runner-readable `<out-dir>/<run-id>/{results.json,report.md,scorecard.md}`.

Stdlib only (plus `ab_eval.*`). Exit codes: 0 passed/dry-run, 1 failed tasks/agents, 2 boundary error.
"""
from __future__ import annotations

import argparse, hashlib, hmac, http.client, json, os, platform, pwd, random, re
import secrets, shlex, shutil, stat, subprocess, sys, tempfile, threading, time
import urllib.parse, uuid, zlib
from dataclasses import dataclass, replace
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path, PurePosixPath
from typing import Callable, Mapping

_SCRIPTS_DIR = Path(__file__).resolve().parents[2]
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))

from ab_eval import models, report as ab_report, runners, stream_parser
from ab_eval.oracles import LAYERS, OracleBundle
from ab_eval.oracles.preflight import _materialize
from ab_eval.oracles.registry import build_manifest, select_bundles

REQUIRED_ENV_VARS: tuple[str, ...] = (
    "SACE_SECRET_DIR", "SACE_ORACLE_DIR", "SACE_AGENT_USER",
    "SACE_RUNNER_USER", "SACE_TOKEN_FILE", "SACE_URL",
)
FORBIDDEN_AGENT_ENV_KEYS: frozenset[str] = frozenset({
    "SACE_SECRET_DIR", "SACE_ORACLE_DIR", "SACE_TOKEN_FILE", "SACE_TOKEN",
    "SACE_RUNNER_USER", "SACE_AGENT_USER", "SACE_SERVER_USER",
    "SACE_SERVER_DATA_DIR", "OPENAI_API_KEY", "SSM_SECRET_PREFIX", "RESULTS_URI",
})
TASK_ALIASES: dict[str, str] = {f"task{i}": f"T{i}" for i in range(1, 7)}

_USERNAME_RE = re.compile(r"^[a-z_][a-z0-9_-]*\$?$")
_LAYER_LINE_RE = re.compile(r"^(\w+): (PASS|FAIL|ERROR)(?=:|$)", re.MULTILINE)
_ALLOWED_ORACLE_FIELDS = frozenset({"oracle_files", "oracle_command", "p2p_command", "reference_files"})
_PROTECTED_FILES = frozenset({"tests/p2p.py", "web/run.mjs", "web/package.json"})
_MAX_BROKER_BODY_BYTES = 32 * 1024 * 1024
_SAFE_ROOT_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
_DEFAULT_AGENT_PATH = "/opt/sace-bench/toolchain/cargo/bin:/usr/local/bin:/usr/bin:/bin"
_DEFAULT_SERVER_DATA_DIR = "/opt/sace-bench/server/data"


class IsolationError(RuntimeError):
    """Fail-closed error raised on any credential, permission, or boundary violation."""


@dataclass(frozen=True)
class LoadedSecrets:
    anthropic_api_key: str
    openai_api_key: str | None
    admin_token: str

    def __repr__(self) -> str:
        return "LoadedSecrets(anthropic_api_key='<redacted>', openai_api_key='<redacted>', admin_token='<redacted>')"


@dataclass(frozen=True)
class ValidatedEnv:
    secret_dir: Path
    oracle_dir: Path
    agent_user: str
    runner_user: str
    server_user: str
    server_data_dir: Path
    token_file: Path
    sace_url: str
    sace_origin: str
    sace_repo: str
    secrets: LoadedSecrets


@dataclass(frozen=True)
class CommandInvocation:
    argv: list[str]
    cwd: Path
    env: dict[str, str]
    user: str
    timeout_s: float
    role: str = "agent"


@dataclass(frozen=True)
class CommandOutcome:
    exit_code: int
    stdout: str
    stderr: str
    wall_s: float
    timed_out: bool = False


@dataclass(frozen=True)
class DriverOptions:
    runner: str = "claude"
    out_dir: Path | None = None
    tasks: str | None = None
    tracks: tuple[str, ...] = models.ALL_TRACKS
    model: str = "claude-opus-5-5"
    agents: int | None = None
    timeout_s: float | None = None
    dry_run: bool = False
    mock_exec: bool = False
    claude_bin: str = "claude"
    sgp_bin: str = "sgp"
    server_bin: str = "sace-server"
    keep: bool = False


Executor = Callable[[CommandInvocation], CommandOutcome]
TokenMinter = Callable[[str, str], str]
FsTypeFn = Callable[[Path], str | None]


def filesystem_type(path: Path, *, mounts_path: Path = Path("/proc/mounts")) -> str | None:
    """Return the Linux mount filesystem type covering `path`, or None if unavailable."""
    try:
        entries = mounts_path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return None
    resolved, best_depth, best_fstype = path.resolve(), -1, None
    for line in entries:
        parts = line.split()
        if len(parts) < 3:
            continue
        mp = Path(parts[1].replace("\\040", " ").replace("\\011", "\t")
                  .replace("\\012", "\n").replace("\\134", "\\"))
        if (resolved == mp or resolved.is_relative_to(mp)) and len(mp.parts) > best_depth:
            best_depth, best_fstype = len(mp.parts), parts[2]
    return best_fstype


def _validate_username(name: str, label: str, *, forbid_root: bool = False) -> str:
    if not _USERNAME_RE.fullmatch(name):
        raise IsolationError(f"{label} is not a valid Unix username: {name!r}")
    if forbid_root and name == "root":
        raise IsolationError(f"{label} must not be root")
    if forbid_root:
        try:
            if pwd.getpwnam(name).pw_uid == 0:
                raise IsolationError(f"{label} must not resolve to UID 0: {name!r}")
        except KeyError:
            pass
    return name


def _require_private_dir(path: Path, label: str) -> os.stat_result:
    try:
        info = os.lstat(path)
    except OSError as error:
        raise IsolationError(f"{label} does not exist or cannot be stated: {path}") from error
    if stat.S_ISLNK(info.st_mode) or not stat.S_ISDIR(info.st_mode):
        raise IsolationError(f"{label} must be a real directory (not symlink): {path}")
    if (mode := stat.S_IMODE(info.st_mode)) != 0o700:
        raise IsolationError(f"{label} must have mode 0700 (got {mode:04o}): {path}")
    return info


def _read_private_secret(path: Path, label: str) -> str:
    try:
        link_info = os.lstat(path)
    except OSError as error:
        raise IsolationError(f"{label} is missing or unreadable: {path}") from error
    if stat.S_ISLNK(link_info.st_mode):
        raise IsolationError(f"{label} must not be a symlink: {path}")
    fd = -1
    try:
        fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise IsolationError(f"{label} must be a regular file: {path}")
        if (mode := stat.S_IMODE(info.st_mode)) != 0o600:
            raise IsolationError(f"{label} must have mode 0600 (got {mode:04o}): {path}")
        with os.fdopen(fd, "r", encoding="utf-8") as handle:
            fd = -1
            value = handle.read().strip()
    except OSError as error:
        raise IsolationError(f"{label} cannot be opened safely: {path}") from error
    finally:
        if fd >= 0:
            os.close(fd)
    if not value:
        raise IsolationError(f"{label} must not be empty: {path}")
    return value


def validate_secret_dir(
    secret_dir: Path, *, require_tmpfs: bool = True, fs_type_fn: FsTypeFn | None = None,
) -> tuple[str, str | None]:
    """Validate `SACE_SECRET_DIR` lives on tmpfs with strict 0700/0600 secret hygiene."""
    _require_private_dir(secret_dir, "SACE_SECRET_DIR")
    if require_tmpfs:
        fstype = (fs_type_fn or filesystem_type)(secret_dir)
        if fstype != "tmpfs":
            raise IsolationError(f"SACE_SECRET_DIR must reside on tmpfs (detected {fstype!r}): {secret_dir}")
    with os.scandir(secret_dir) as entries:
        for entry in entries:
            info = os.lstat(entry.path)
            if stat.S_ISLNK(info.st_mode):
                raise IsolationError(f"SACE_SECRET_DIR must not contain symlinks: {entry.name}")
            if stat.S_IMODE(info.st_mode) & 0o077:
                raise IsolationError(
                    f"SACE_SECRET_DIR entry {entry.name!r} has non-private mode {stat.S_IMODE(info.st_mode):04o}"
                )
    anthropic_key = _read_private_secret(secret_dir / "ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY")
    openai_path = secret_dir / "OPENAI_API_KEY"
    openai_key = _read_private_secret(openai_path, "OPENAI_API_KEY") if os.path.lexists(openai_path) else None
    return anthropic_key, openai_key


def validate_environment(
    env: Mapping[str, str] | None = None, *, require_tmpfs: bool = True, fs_type_fn: FsTypeFn | None = None,
) -> ValidatedEnv:
    """Validate the full `run-benchmark.sh` environment contract fail-closed."""
    source = os.environ if env is None else env
    missing = [key for key in REQUIRED_ENV_VARS if not (source.get(key) or "").strip()]
    if missing:
        raise IsolationError("missing required environment variable(s): " + ", ".join(missing))

    agent_user = _validate_username(source["SACE_AGENT_USER"].strip(), "SACE_AGENT_USER", forbid_root=True)
    runner_user = _validate_username(source["SACE_RUNNER_USER"].strip(), "SACE_RUNNER_USER", forbid_root=True)
    if agent_user == runner_user:
        raise IsolationError("SACE_AGENT_USER and SACE_RUNNER_USER must be distinct principals")
    server_user = _validate_username(
        (source.get("SACE_SERVER_USER") or "bench-server").strip(), "SACE_SERVER_USER", forbid_root=True
    )
    sace_url = source["SACE_URL"].strip()
    try:
        sace_origin, sace_repo = runners.sgp_server_address(sace_url)
    except runners.EvalError as error:
        raise IsolationError(f"invalid SACE_URL: {error}") from error

    secret_dir, oracle_dir = Path(source["SACE_SECRET_DIR"].strip()), Path(source["SACE_ORACLE_DIR"].strip())
    token_file = Path(source["SACE_TOKEN_FILE"].strip())
    server_data_dir = Path((source.get("SACE_SERVER_DATA_DIR") or _DEFAULT_SERVER_DATA_DIR).strip())

    _require_private_dir(oracle_dir, "SACE_ORACLE_DIR")
    admin_token = _read_private_secret(token_file, "SACE_TOKEN_FILE")
    anthropic_key, openai_key = validate_secret_dir(secret_dir, require_tmpfs=require_tmpfs, fs_type_fn=fs_type_fn)
    resolved_secret, resolved_oracle = secret_dir.resolve(), oracle_dir.resolve()
    if (resolved_secret == resolved_oracle
            or resolved_secret.is_relative_to(resolved_oracle)
            or resolved_oracle.is_relative_to(resolved_secret)):
        raise IsolationError("SACE_SECRET_DIR and SACE_ORACLE_DIR must be disjoint directories")
    return ValidatedEnv(
        secret_dir=resolved_secret, oracle_dir=resolved_oracle,
        agent_user=agent_user, runner_user=runner_user, server_user=server_user,
        server_data_dir=server_data_dir, token_file=token_file.resolve(),
        sace_url=sace_url, sace_origin=sace_origin, sace_repo=sace_repo,
        secrets=LoadedSecrets(anthropic_key, openai_key, admin_token),
    )


class CredentialBroker:
    """Loopback-only HTTP broker keeping real Anthropic credentials out of `bench-agent`."""

    def __init__(self, anthropic_api_key: str, *, upstream_url: str = "https://api.anthropic.com",
                 timeout_s: float = 120.0) -> None:
        parsed = urllib.parse.urlsplit(upstream_url)
        if parsed.scheme not in {"http", "https"} or not parsed.hostname:
            raise IsolationError(f"invalid broker upstream URL: {upstream_url!r}")
        self._api_key, self._scheme, self._host = anthropic_api_key, parsed.scheme, parsed.hostname
        self._port = parsed.port or (443 if parsed.scheme == "https" else 80)
        self._timeout_s = timeout_s
        self.token = "sace-broker-" + secrets.token_urlsafe(32)
        self._server: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    @property
    def base_url(self) -> str:
        if self._server is None:
            raise IsolationError("credential broker is not running")
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def start(self) -> CredentialBroker:
        broker = self
        hop_headers = frozenset({
            "host", "authorization", "x-api-key", "connection",
            "proxy-connection", "transfer-encoding", "keep-alive", "upgrade",
        })

        class _Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

            def _reject(self, code: int, message: str) -> None:
                payload = json.dumps({"error": {"type": "broker_error", "message": message}}).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(payload)

            def _proxy(self, method: str) -> None:
                auth = self.headers.get("Authorization") or ""
                bearer = auth[7:].strip() if auth.lower().startswith("bearer ") else ""
                candidate = (self.headers.get("x-api-key") or "") or bearer
                if not candidate or not hmac.compare_digest(candidate, broker.token):
                    return self._reject(401, "unauthorized broker token")
                parsed = urllib.parse.urlsplit(self.path)
                if (parsed.scheme or parsed.netloc or any(c in self.path for c in ("\r", "\n"))
                        or not parsed.path.startswith("/v1/")
                        or ".." in PurePosixPath(parsed.path).parts):
                    return self._reject(403, "disallowed upstream path")
                try:
                    length = int(self.headers.get("Content-Length") or "0")
                except ValueError:
                    return self._reject(400, "invalid Content-Length")
                if length < 0 or length > _MAX_BROKER_BODY_BYTES:
                    return self._reject(413, "request body exceeds broker limit")
                body = self.rfile.read(length) if length else b""
                headers = {k: v for k, v in self.headers.items() if k.lower() not in hop_headers}
                headers.update({"x-api-key": broker._api_key, "Host": broker._host})
                target = parsed.path + (f"?{parsed.query}" if parsed.query else "")
                conn_cls = http.client.HTTPSConnection if broker._scheme == "https" else http.client.HTTPConnection
                conn = conn_cls(broker._host, broker._port, timeout=broker._timeout_s)
                try:
                    conn.request(method, target, body=body, headers=headers)
                    resp = conn.getresponse()
                    self.send_response(resp.status, resp.reason)
                    for key, value in resp.getheaders():
                        if key.lower() not in {"connection", "transfer-encoding", "keep-alive"}:
                            self.send_header(key, value)
                    self.send_header("Connection", "close")
                    self.end_headers()
                    while chunk := resp.read(8192):
                        self.wfile.write(chunk)
                        self.wfile.flush()
                except (OSError, http.client.HTTPException):
                    self._reject(502, "upstream provider request failed")
                finally:
                    conn.close()

            def do_POST(self) -> None:  # noqa: N802
                self._proxy("POST")

            def do_GET(self) -> None:  # noqa: N802
                self._proxy("GET")

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self._server.daemon_threads = True
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None

    def __enter__(self) -> CredentialBroker:
        return self.start()

    def __exit__(self, *_: object) -> None:
        self.stop()


def build_user_command(
    cmd: list[str], *, user: str, env: Mapping[str, str], use_runuser: bool | None = None,
) -> tuple[list[str], dict[str, str]]:
    """Wrap `cmd` in `runuser -u <user> -- env -i ...` when running as root on Linux."""
    run_isolated = (
        use_runuser if use_runuser is not None
        else (sys.platform.startswith("linux") and hasattr(os, "geteuid") and os.geteuid() == 0)
    )
    if run_isolated:
        wrapped = ["runuser", "-u", user, "--", "env", "-i",
                   *(f"{key}={value}" for key, value in sorted(env.items())), *cmd]
        return wrapped, {"PATH": _SAFE_ROOT_PATH}
    return list(cmd), dict(env)


def default_subprocess_executor(
    invocation: CommandInvocation, *, use_runuser: bool | None = None,
) -> CommandOutcome:
    """Execute one command with sanitized env (and `runuser` isolation when root on Linux)."""
    argv, proc_env = build_user_command(invocation.argv, user=invocation.user, env=invocation.env, use_runuser=use_runuser)
    start = time.monotonic()
    try:
        proc = subprocess.run(argv, cwd=invocation.cwd, env=proc_env, capture_output=True,
                              encoding="utf-8", errors="replace", timeout=invocation.timeout_s, check=False)
        return CommandOutcome(proc.returncode, proc.stdout, proc.stderr, round(time.monotonic() - start, 3))
    except subprocess.TimeoutExpired as error:
        out = error.stdout.decode("utf-8", "replace") if isinstance(error.stdout, bytes) else (error.stdout or "")
        err = error.stderr.decode("utf-8", "replace") if isinstance(error.stderr, bytes) else (error.stderr or "")
        return CommandOutcome(124, out, err, round(time.monotonic() - start, 3), timed_out=True)
    except OSError as error:
        return CommandOutcome(127, "", str(error), round(time.monotonic() - start, 3))


def build_agent_env(
    *, agent_user: str, home_dir: Path, tmp_dir: Path, base_path: str | None = None,
    broker_url: str | None = None, broker_token: str | None = None,
    sace_env: Mapping[str, str] | None = None,
) -> dict[str, str]:
    """Construct a strictly allowlisted environment for `SACE_AGENT_USER`."""
    env: dict[str, str] = {
        "HOME": str(home_dir), "USER": agent_user, "LOGNAME": agent_user, "TMPDIR": str(tmp_dir),
        "PATH": base_path if base_path is not None else os.environ.get("PATH", _DEFAULT_AGENT_PATH),
        "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
    }
    for key in ("RUSTUP_HOME", "CARGO_HOME", "RUSTUP_TOOLCHAIN"):
        if value := os.environ.get(key):
            env[key] = value
    if broker_url and broker_token:
        env["ANTHROPIC_BASE_URL"], env["ANTHROPIC_API_KEY"] = broker_url, broker_token
    if sace_env:
        for key in ("SACE_URL", "SACE_REPO", "SACE_AGENT", "SACE_SGP_SESSION", "SACE_AB_REF"):
            if key in sace_env:
                env[key] = sace_env[key]
        if "PATH" in sace_env:
            env["PATH"] = sace_env["PATH"]
    return env


def assert_sanitized_agent_env(agent_env: Mapping[str, str], validated: ValidatedEnv) -> None:
    """Fail closed if any secret, admin token, oracle path, or forbidden key enters agent env."""
    for key in agent_env:
        upper = key.upper()
        if upper in FORBIDDEN_AGENT_ENV_KEYS or upper.startswith(("AWS_", "SSM_")):
            raise IsolationError(f"forbidden environment key exposed to agent: {key}")
    forbidden = [
        str(validated.secret_dir), str(validated.oracle_dir), str(validated.token_file),
        validated.secrets.anthropic_api_key, validated.secrets.admin_token,
    ]
    if validated.secrets.openai_api_key:
        forbidden.append(validated.secrets.openai_api_key)
    for key, value in agent_env.items():
        for needle in forbidden:
            if needle and needle in value:
                raise IsolationError(f"restricted path or credential leaked in agent env var {key}")


def build_runner_env(
    *, runner_user: str, oracle_dir: Path, tmp_dir: Path, base_path: str | None = None,
) -> dict[str, str]:
    """Construct a sanitized grading environment for `SACE_RUNNER_USER` (no provider keys)."""
    home = f"/home/{runner_user}" if Path(f"/home/{runner_user}").is_dir() else str(tmp_dir)
    env: dict[str, str] = {
        "HOME": home, "USER": runner_user, "LOGNAME": runner_user, "TMPDIR": str(tmp_dir),
        "PATH": base_path if base_path is not None else os.environ.get("PATH", _DEFAULT_AGENT_PATH),
        "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8", "SACE_ORACLE_DIR": str(oracle_dir),
    }
    for key in ("RUSTUP_HOME", "CARGO_HOME", "RUSTUP_TOOLCHAIN", "ORACLE_TSC"):
        if value := os.environ.get(key):
            env[key] = value
    if "ORACLE_TSC" not in env:
        local = _SCRIPTS_DIR.parent / "adapters" / "ts" / "node_modules" / ".bin"
        if (compiler := shutil.which("tsc") or shutil.which("tsc", path=str(local))) is not None:
            env["ORACLE_TSC"] = str(Path(compiler).resolve())
    return env


def _chown_for_user(path: Path, username: str, *, recursive: bool = False) -> None:
    if not (hasattr(os, "geteuid") and os.geteuid() == 0):
        return
    entry = pwd.getpwnam(username)
    os.chown(path, entry.pw_uid, entry.pw_gid)
    if recursive and path.is_dir() and not path.is_symlink():
        for root, dirs, files in os.walk(path, followlinks=False):
            for name in (*dirs, *files):
                os.lchown(os.path.join(root, name), entry.pw_uid, entry.pw_gid)


def load_bundles(raw_tasks: str | None, oracle_dir: Path) -> tuple[OracleBundle, ...]:
    """Select held-out `OracleBundle` definitions, overlaying `<oracle_dir>/<task_id>.json` if staged."""
    task_ids: list[str] | None = None
    if raw_tasks is not None:
        parts = [part.strip() for part in raw_tasks.split(",") if part.strip()]
        if not parts:
            raise ValueError("expected at least one task ID")
        task_ids = [TASK_ALIASES.get(part.casefold(), part.upper()) for part in parts]
    loaded: list[OracleBundle] = []
    for bundle in select_bundles(task_ids):
        overlay_path = oracle_dir / f"{bundle.task_id}.json"
        if os.path.lexists(overlay_path):
            if os.path.islink(overlay_path):
                raise IsolationError(f"oracle overlay must not be a symlink: {overlay_path}")
            data = json.loads(overlay_path.read_text(encoding="utf-8"))
            if not isinstance(data, dict) or not data or data.keys() - _ALLOWED_ORACLE_FIELDS:
                raise IsolationError(f"invalid oracle overlay fields in {overlay_path}")
            bundle = replace(bundle, **data)
        bundle.validate()
        loaded.append(bundle)
    return tuple(loaded)


def _copy_detached_candidate(src: Path, dst: Path) -> str | None:
    """Copy candidate tree into `dst` ignoring `.git`; reject symlinks or `.heldout/`."""
    src_root = src.resolve()
    dst.mkdir(parents=True, exist_ok=True)
    for current, dirs, files in os.walk(src_root, followlinks=False):
        rel_dir = Path(current).relative_to(src_root)
        if ".git" in dirs:
            dirs.remove(".git")
        for is_dir, names in ((True, list(dirs)), (False, files)):
            for name in names:
                full, rel = Path(current) / name, rel_dir / name
                if full.is_symlink():
                    return f"candidate contains prohibited symlink: {rel.as_posix()}"
                if rel.parts and rel.parts[0] == ".heldout":
                    return f"candidate contains prohibited held-out path: {rel.as_posix()}"
                target = dst / rel
                if is_dir:
                    target.mkdir(parents=True, exist_ok=True)
                else:
                    target.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(full, target, follow_symlinks=False)
    return None


def grade_candidate_detached(
    candidate_dir: Path, bundle: OracleBundle, *, validated: ValidatedEnv,
    runner_executor: Executor, timeout_s: float = 120.0,
) -> models.OracleVerdict:
    """Grade a detached copy of `candidate_dir` strictly as `SACE_RUNNER_USER`."""
    bundle.validate()
    checksums = {name: hashlib.sha256(text.encode("utf-8")).hexdigest()
                 for name, text in sorted(bundle.oracle_files.items())}
    with tempfile.TemporaryDirectory(prefix=f"aws-grade-{bundle.task_id.lower()}-") as scratch:
        scratch_root = Path(scratch)
        os.chmod(scratch_root, 0o700)
        detached = scratch_root / "candidate"
        if (rejection := _copy_detached_candidate(candidate_dir, detached)) is not None:
            return models.OracleVerdict(False, False, False, checksums, detail=rejection)

        tampered = [
            name for name, expected in bundle.baseline_files.items()
            if (name in _PROTECTED_FILES or name.startswith("tests/")) and (
                not (target := runners.oracle_path(detached, name)).is_file()
                or target.is_symlink() or target.read_bytes() != expected.encode("utf-8")
            )
        ]
        if tampered:
            return models.OracleVerdict(
                False, False, False, checksums,
                detail="baseline tests changed or missing: " + ", ".join(sorted(tampered)),
            )

        p2p_dir, oracle_dir, runner_tmp = scratch_root / "p2p", scratch_root / "oracle", scratch_root / "tmp"
        runner_tmp.mkdir(mode=0o700)
        shutil.copytree(detached, p2p_dir, symlinks=False)
        shutil.copytree(detached, oracle_dir, symlinks=False)
        _materialize(oracle_dir, bundle.oracle_files)
        _chown_for_user(scratch_root, validated.runner_user, recursive=True)

        runner_env = build_runner_env(runner_user=validated.runner_user, oracle_dir=validated.oracle_dir, tmp_dir=runner_tmp)
        p2p_cmd = [sys.executable, *bundle.p2p_command[1:]] if bundle.p2p_command[:1] == ["python3"] else list(bundle.p2p_command)
        ora_cmd = [sys.executable, *bundle.oracle_command[1:]] if bundle.oracle_command[:1] == ["python3"] else list(bundle.oracle_command)
        p2p_out = runner_executor(CommandInvocation(p2p_cmd, p2p_dir, runner_env, validated.runner_user, timeout_s, "runner_p2p"))
        ora_out = runner_executor(CommandInvocation(ora_cmd, oracle_dir, runner_env, validated.runner_user, timeout_s, "runner_oracle"))

    parsed = dict(_LAYER_LINE_RE.findall(ora_out.stdout))
    layer_bools = {layer: parsed.get(layer) == "PASS" for layer in LAYERS}
    p2p_ok = p2p_out.exit_code == 0 and not p2p_out.timed_out
    f2p_ok = ora_out.exit_code == 0 and not ora_out.timed_out and all(layer_bools.values())
    details = ([] if p2p_ok else [f"p2p exit={p2p_out.exit_code}"])
    if not f2p_ok:
        failed = [name for name, ok in layer_bools.items() if not ok]
        details.append(f"oracle exit={ora_out.exit_code}" + (f" failed={','.join(failed)}" if failed else ""))
    return models.OracleVerdict(
        f2p_passed=f2p_ok, p2p_passed=p2p_ok, existing_tests_intact=True,
        oracle_sha256=checksums, layer_results=layer_bools, detail="; ".join(details),
    )


def _write_scoped_sgp_artifacts(
    agent_root: Path, agent_id: str, scoped_token: str, sgp_bin: str, agent_user: str,
) -> tuple[Path, Path]:
    token_dir, bin_dir = agent_root / "token", agent_root / "bin"
    token_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    bin_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    token_path = token_dir / f"{agent_id}.token"
    fd = os.open(token_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0), 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            fd = -1
            handle.write(scoped_token + "\n")
    finally:
        if fd >= 0:
            os.close(fd)
    shim = bin_dir / "sgp"
    shim.write_text(
        "#!/bin/sh\n"
        f'if [ "$1" = hook-guard ]; then exec {shlex.quote(sgp_bin)} "$@"; fi\n'
        f'exec {shlex.quote(sgp_bin)} --server "$SACE_URL" --repo "$SACE_REPO" '
        f'--token-file {shlex.quote(str(token_path))} --session "$SACE_SGP_SESSION" '
        '--ref "$SACE_AB_REF" "$@"\n', encoding="utf-8",
    )
    os.chmod(shim, 0o700)
    _chown_for_user(agent_root, agent_user, recursive=True)
    return token_path, bin_dir


class AwsIsolatedDriver:
    """Coordinates isolated agent execution and held-out oracle grading for AWS runs."""

    def __init__(
        self, validated: ValidatedEnv, options: DriverOptions, *,
        agent_executor: Executor | None = None, runner_executor: Executor | None = None,
        token_minter: TokenMinter | None = None, use_runuser: bool | None = None,
    ) -> None:
        self.validated, self.options, self.use_runuser = validated, options, use_runuser
        self._agent_executor, self._runner_executor, self._token_minter = agent_executor, runner_executor, token_minter
        self._mock_sace_trees: dict[str, Path] = {}

    def _mint_scoped_token(self, agent_id: str, repo_id: str) -> str:
        if self._token_minter is not None:
            token = self._token_minter(agent_id, repo_id)
        elif self.options.mock_exec or self.options.runner == "mock":
            token = f"sace_scoped_{agent_id}_{hashlib.sha256(f'{repo_id}:{agent_id}:scoped'.encode()).hexdigest()[:24]}"
        else:
            cmd = [self.options.server_bin, "token", "create", "--data-dir", str(self.validated.server_data_dir),
                   "--agent", agent_id, "--role", "commit", "--repo", repo_id]
            out = default_subprocess_executor(
                CommandInvocation(cmd, Path("/tmp"), {"PATH": _SAFE_ROOT_PATH}, self.validated.server_user, 30.0, "token_mint"),
                use_runuser=self.use_runuser,
            )
            if out.exit_code != 0:
                raise IsolationError(f"failed to mint scoped token for {agent_id}: {out.stderr.strip()}")
            token = str(json.loads(out.stdout)["token"]).strip()
        if not token or hmac.compare_digest(token, self.validated.secrets.admin_token):
            raise IsolationError(f"scoped token for {agent_id} must be non-empty and distinct from admin token")
        return token

    def _run_agent(self, invocation: CommandInvocation, bundle: OracleBundle, track: str, idx: int) -> CommandOutcome:
        if invocation.user != self.validated.agent_user:
            raise IsolationError(f"agent command user mismatch: {invocation.user!r}")
        assert_sanitized_agent_env(invocation.env, self.validated)
        if self._agent_executor is not None:
            return self._agent_executor(invocation)
        if self.options.mock_exec or self.options.runner == "mock":
            agent_id = f"agent-{idx}"
            if idx == 0:
                if track == models.TRACK_WORKTREE:
                    _materialize(invocation.cwd, bundle.reference_files)
                    runners._sh(runners.GIT + ["add", "-A"], cwd=invocation.cwd)
                    runners._sh(runners.GIT + ["commit", "-q", "-m", f"{agent_id}: reference"], cwd=invocation.cwd)
                elif (staging := self._mock_sace_trees.get(bundle.task_id)) is not None:
                    _materialize(staging, bundle.reference_files)
            seed = zlib.crc32(f"{track}|{bundle.task_id}|{idx}|{self.options.model}".encode("utf-8"))
            lines = runners.mock_stream(random.Random(seed), track, agent_id, self.options.model)
            return CommandOutcome(0, "\n".join(lines) + "\n", "", 0.01)
        return default_subprocess_executor(invocation, use_runuser=self.use_runuser)

    def _run_grader(self, invocation: CommandInvocation, bundle: OracleBundle) -> CommandOutcome:
        if invocation.user != self.validated.runner_user:
            raise IsolationError(f"grader command user mismatch: {invocation.user!r}")
        if self._runner_executor is not None:
            return self._runner_executor(invocation)
        if self.options.mock_exec or self.options.runner == "mock":
            if invocation.role == "runner_p2p":
                return (CommandOutcome(1, "", "heldout leaked into p2p sandbox", 0.01)
                        if (invocation.cwd / ".heldout").exists() else CommandOutcome(0, "p2p ok\n", "", 0.01))
            if not (invocation.cwd / ".heldout").is_dir():
                return CommandOutcome(2, "", "missing .heldout directory in oracle sandbox", 0.01)
            matches = all((invocation.cwd / rel).is_file() and (invocation.cwd / rel).read_bytes() == content.encode("utf-8")
                          for rel, content in bundle.reference_files.items())
            if matches:
                return CommandOutcome(0, "\n".join(f"{layer}: PASS" for layer in LAYERS) + "\n", "", 0.01)
            return CommandOutcome(1, "audit: PASS\nacceptance: FAIL: mismatch\nproperties: FAIL: mismatch\nintegration: FAIL: mismatch\n", "", 0.01)
        return default_subprocess_executor(invocation, use_runuser=self.use_runuser)

    def _run_agent_pool(
        self, bundle: OracleBundle, task: models.TaskSpec, track: str, ref_fn: Callable[[int], str],
        cwds: list[Path], agent_home: Path, agent_tmp: Path, broker: CredentialBroker | None,
        extra_args: list[str], timeout_s: float, result: models.TrackResult,
        sace_envs: list[dict[str, str]] | None = None,
    ) -> float:
        n_agents = len(cwds)
        eval_cfg = models.EvalConfig(runner=self.options.runner, model=self.options.model, agents=n_agents,
                                     claude_bin=self.options.claude_bin, sgp_bin=self.options.sgp_bin)
        t_start, collected, errors, lock = time.monotonic(), [], [], threading.Lock()

        def worker(idx: int) -> None:
            try:
                agent_id, base_prompt = f"agent-{idx}", bundle.prompt_for(min(idx + 1, bundle.agents))
                prompt = (runners.WorktreeRunner.preamble(task, idx, n_agents) + base_prompt
                          if track == models.TRACK_WORKTREE
                          else runners.SaceRunner.preamble(task, idx, n_agents, ref_fn(idx)) + base_prompt)
                cmd = runners.build_claude_cmd(eval_cfg, task, prompt, extra_args)
                env = build_agent_env(
                    agent_user=self.validated.agent_user, home_dir=agent_home, tmp_dir=agent_tmp,
                    broker_url=broker.base_url if broker else None, broker_token=broker.token if broker else None,
                    sace_env=sace_envs[idx] if sace_envs else None,
                )
                out = self._run_agent(CommandInvocation(cmd, cwds[idx], env, self.validated.agent_user, timeout_s),
                                      bundle, track, idx)
                runner_out = models.RunnerOutput(out.exit_code, out.stdout.splitlines(), out.stderr, out.wall_s, out.timed_out)
                metrics = stream_parser.parse_lines(runner_out.stdout_lines)
                tel = stream_parser.to_agent_telemetry(metrics, agent_id=agent_id, track=track, task_id=bundle.task_id,
                                                       model=self.options.model, runner_output=runner_out)
                with lock:
                    collected.append((tel, metrics.conflicts, metrics.rebases))
            except BaseException as exc:  # noqa: BLE001
                with lock:
                    errors.append(exc)

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(n_agents)]
        for thread in threads: thread.start()
        for thread in threads: thread.join()
        if errors: raise errors[0]
        for tel, conflicts, rebases in sorted(collected, key=lambda item: item[0].agent_id):
            result.agents.append(tel); result.conflicts += conflicts; result.retries += rebases
        return round(time.monotonic() - t_start, 3)

    def _grade_and_record(
        self, candidate_dir: Path, bundle: OracleBundle, timeout_s: float,
        setup_s: float, agents_s: float, integration_s: float, result: models.TrackResult,
    ) -> None:
        t_grade = time.monotonic()
        verdict = grade_candidate_detached(
            candidate_dir, bundle, validated=self.validated,
            runner_executor=lambda inv: self._run_grader(inv, bundle), timeout_s=timeout_s,
        )
        grade_s = round(time.monotonic() - t_grade, 3)
        result.oracle_verdicts[bundle.task_id] = verdict
        result.task_results[bundle.task_id] = verdict.passed
        result.phase_timings[bundle.task_id] = models.PhaseTimings(
            setup_s=setup_s, agents_s=agents_s, integration_s=integration_s, compile_and_test_s=grade_s,
            total_to_green_s=round(setup_s + agents_s + integration_s + grade_s, 3) if verdict.passed else None,
        )

    def _run_worktree_task(self, bundle: OracleBundle, task: models.TaskSpec, task_work: Path,
                           broker: CredentialBroker | None, result: models.TrackResult) -> None:
        n_agents = self.options.agents if self.options.agents is not None else bundle.agents
        timeout_s, t0 = self.options.timeout_s or task.timeout_s, time.monotonic()
        repo, worktrees = task_work / "repo", task_work / "worktrees"
        runners.write_fixture(task, repo, git=True)
        worktrees.mkdir(parents=True)
        agent_dirs: list[Path] = []
        for idx in range(n_agents):
            wt_dir = worktrees / f"agent-{idx}"
            runners._sh(runners.GIT + ["worktree", "add", "-q", "-b", f"agent-{idx}", str(wt_dir), "main"], cwd=repo)
            agent_dirs.append(wt_dir)
        agent_home, agent_tmp = task_work / "agent-home", task_work / "agent-tmp"
        agent_home.mkdir(mode=0o700)
        agent_tmp.mkdir(mode=0o700)
        for path, rec in ((repo, True), (worktrees, True), (agent_home, False), (agent_tmp, False)):
            _chown_for_user(path, self.validated.agent_user, recursive=rec)
        setup_s = round(time.monotonic() - t0, 3)

        agents_s = self._run_agent_pool(
            bundle, task, models.TRACK_WORKTREE, lambda idx: f"agent-{idx}",
            agent_dirs, agent_home, agent_tmp, broker, list(runners.WORKTREE_AGENT_ARGS), timeout_s, result,
        )
        t_int = time.monotonic()
        for idx, wt_dir in enumerate(agent_dirs):
            branch = f"agent-{idx}"
            if runners._sh(runners.GIT + ["status", "--porcelain"], cwd=wt_dir).stdout.strip():
                runners._sh(runners.GIT + ["add", "-A"], cwd=wt_dir)
                runners._sh(runners.GIT + ["commit", "-q", "-m", f"{branch}: uncommitted"], cwd=wt_dir)
            if int(runners._sh(runners.GIT + ["rev-list", "--count", f"main..{branch}"], cwd=repo).stdout.strip() or "0") == 0:
                continue
            merge = runners._sh(runners.GIT + ["merge", "--no-ff", "--no-edit", branch], cwd=repo, check=False)
            if merge.returncode != 0:
                result.conflicts += 1
                runners._sh(runners.GIT + ["merge", "--abort"], cwd=repo, check=False)
                result.notes.append(f"{bundle.task_id}: merge conflict on {branch}")
            else:
                result.commits += 1
        self._grade_and_record(repo, bundle, timeout_s, setup_s, agents_s, round(time.monotonic() - t_int, 3), result)

    def _run_sace_task(self, bundle: OracleBundle, task: models.TaskSpec, task_work: Path,
                       run_id: str, broker: CredentialBroker | None, result: models.TrackResult) -> None:
        n_agents = self.options.agents if self.options.agents is not None else bundle.agents
        timeout_s, t0 = self.options.timeout_s or task.timeout_s, time.monotonic()
        repo_id, ref, baseline_dir = f"bench-{run_id[:12]}-{bundle.task_id.lower()}", "main", task_work / "baseline"
        _materialize(baseline_dir, bundle.baseline_files)
        use_mock = self.options.mock_exec or self.options.runner == "mock"
        if use_mock:
            self._mock_sace_trees[bundle.task_id] = baseline_dir
        else:
            reg_cmd = [self.options.server_bin, "repo", "register", "--data-dir", str(self.validated.server_data_dir),
                       "--id", repo_id, "--root", str(baseline_dir), "--import", "--agent", "aws-runner-setup"]
            reg_out = default_subprocess_executor(
                CommandInvocation(reg_cmd, task_work, {"PATH": _SAFE_ROOT_PATH}, self.validated.server_user, 120.0, "repo_register"),
                use_runuser=self.use_runuser,
            )
            if reg_out.exit_code != 0:
                raise IsolationError(f"failed to register SACE repo {repo_id}: {reg_out.stderr.strip()}")

        session_prefix = uuid.uuid4().hex[:12]
        agent_home, agent_tmp = task_work / "agent-home", task_work / "agent-tmp"
        agent_home.mkdir(mode=0o700)
        agent_tmp.mkdir(mode=0o700)
        _chown_for_user(agent_home, self.validated.agent_user)
        _chown_for_user(agent_tmp, self.validated.agent_user)
        sgp_bin = shutil.which(self.options.sgp_bin) or self.options.sgp_bin
        agents_dir = task_work / "agents"
        agents_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(agents_dir, 0o711)
        cwds, sace_envs = [], []
        for idx in range(n_agents):
            agent_id, agent_root = f"agent-{idx}", agents_dir / f"agent-{idx}"
            agent_cwd = agent_root / "cwd"
            agent_cwd.mkdir(mode=0o700, parents=True)
            _, bin_dir = _write_scoped_sgp_artifacts(
                agent_root, agent_id, self._mint_scoped_token(agent_id, repo_id), sgp_bin, self.validated.agent_user
            )
            cwds.append(agent_cwd)
            sace_envs.append({
                "SACE_URL": self.validated.sace_origin, "SACE_REPO": repo_id,
                "SACE_AGENT": agent_id, "SACE_SGP_SESSION": f"{session_prefix}-{agent_id}",
                "SACE_AB_REF": ref, "PATH": str(bin_dir) + os.pathsep + os.environ.get("PATH", _DEFAULT_AGENT_PATH),
            })
        setup_s = round(time.monotonic() - t0, 3)

        agents_s = self._run_agent_pool(
            bundle, task, models.TRACK_SACE, lambda _: ref, cwds, agent_home, agent_tmp,
            broker, list(runners.SACE_AGENT_ARGS), timeout_s, result, sace_envs=sace_envs,
        )
        t_int, export_dir = time.monotonic(), task_work / "export"
        if use_mock:
            shutil.copytree(baseline_dir, export_dir, symlinks=False)
            result.commits += n_agents
        else:
            export_dir.mkdir(mode=0o700)
            _chown_for_user(export_dir, self.validated.runner_user)
            exp_cmd = [sgp_bin, "--server", self.validated.sace_origin, "--repo", repo_id,
                       "--token-file", str(self.validated.token_file), "--no-tx", "--ref", ref,
                       "export-git", "--out", str(export_dir)]
            exp_out = default_subprocess_executor(
                CommandInvocation(exp_cmd, task_work, {"PATH": _DEFAULT_AGENT_PATH}, self.validated.runner_user, timeout_s, "sace_export"),
                use_runuser=self.use_runuser,
            )
            if exp_out.exit_code != 0:
                raise IsolationError(f"failed to export SACE ref {ref}: {exp_out.stderr.strip()}")
            result.commits += sum(1 for tel in result.agents if tel.task_id == bundle.task_id and tel.success)
        self._grade_and_record(export_dir, bundle, timeout_s, setup_s, agents_s, round(time.monotonic() - t_int, 3), result)

    def execute(self, bundles: tuple[OracleBundle, ...]) -> tuple[models.RunReport, Path]:
        """Run selected tracks and bundles and write `<out-dir>/<run-id>/{results.json,report.md}`."""
        if self.options.out_dir is None:
            raise IsolationError("--out-dir is required unless --dry-run is set")
        run_id = time.strftime("%Y%m%d-%H%M%S") + "-" + uuid.uuid4().hex[:6]
        tasks = [
            models.TaskSpec(
                task_id=b.task_id, title=b.title, prompt=b.prompt, files=dict(b.baseline_files),
                check_command=list(b.p2p_command), timeout_s=self.options.timeout_s or 900.0,
                tags=[lang.lower() for lang in b.languages], oracle_files=dict(b.oracle_files),
                oracle_command=list(b.oracle_command), p2p_command=list(b.p2p_command),
                reference_files=dict(b.reference_files),
            ) for b in bundles
        ]
        default_agents = self.options.agents if self.options.agents is not None else max(b.agents for b in bundles)
        report_cfg = models.EvalConfig(
            runner="mock" if self.options.mock_exec else self.options.runner,
            model=self.options.model, agents=default_agents, tasks=[b.task_id for b in bundles],
            tracks=list(self.options.tracks), sace_url=self.validated.sace_origin, sace_token_file=None,
            out_dir=self.options.out_dir, claude_bin=self.options.claude_bin, timeout_s=self.options.timeout_s,
            keep=self.options.keep, sace_mode="sgp-cli", sgp_bin=self.options.sgp_bin, oracle_dir=None,
        )
        manifest = build_manifest(bundles)
        preflight = {
            tid: {"manifest_sha256": entry["sha256"], "bundle_sha256": manifest["sha256"],
                  "oracle_sha256": dict(entry["oracle_files"])}
            for tid, entry in manifest["tasks"].items()
        }
        report = models.RunReport(
            run_id=run_id, config=report_cfg, started_at=datetime.now(timezone.utc).isoformat(timespec="seconds"),
            platform=f"{sys.platform} {platform.machine()}", tasks=tasks, oracle_preflight=preflight,
        )
        work_root = Path(tempfile.mkdtemp(prefix=f"sace-aws-runner-{run_id}-"))
        os.chmod(work_root, 0o711)
        use_broker = not self.options.mock_exec and self.options.runner == "claude"
        broker = CredentialBroker(self.validated.secrets.anthropic_api_key) if use_broker else None
        try:
            if broker is not None:
                broker.start()
            for track in self.options.tracks:
                t_track, track_result = time.monotonic(), models.TrackResult(track=track, model=self.options.model)
                for bundle, task in zip(bundles, tasks):
                    task_work = work_root / track / bundle.task_id
                    task_work.mkdir(parents=True, exist_ok=True)
                    os.chmod(work_root / track, 0o711)
                    os.chmod(task_work, 0o711)
                    if track == models.TRACK_WORKTREE:
                        self._run_worktree_task(bundle, task, task_work, broker, track_result)
                    elif track == models.TRACK_SACE:
                        self._run_sace_task(bundle, task, task_work, run_id, broker, track_result)
                    else:
                        raise IsolationError(f"unsupported track: {track!r}")
                track_result.wall_s = round(time.monotonic() - t_track, 3)
                report.tracks.append(track_result)
        finally:
            if broker is not None:
                broker.stop()
            if not self.options.keep:
                shutil.rmtree(work_root, ignore_errors=True)

        report.comparisons = list(ab_report.build_comparisons(report.tracks))
        report.finished_at = datetime.now(timezone.utc).isoformat(timespec="seconds")
        run_out_dir = Path(self.options.out_dir) / run_id
        Path(self.options.out_dir).mkdir(parents=True, exist_ok=True)
        run_out_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        for path in ab_report.write_report(report, run_out_dir):
            os.chmod(path, 0o600)
        os.chmod(run_out_dir, 0o700)
        _chown_for_user(Path(self.options.out_dir), self.validated.runner_user)
        _chown_for_user(run_out_dir, self.validated.runner_user, recursive=True)
        return report, run_out_dir


def parse_options(argv: list[str] | None = None) -> DriverOptions:
    parser = argparse.ArgumentParser(description="Isolated Wave 5 AWS benchmark driver for SACE A/B evaluations.")
    for flags, kw in (
        (("--runner",), {"choices": models.RUNNERS, "default": "claude"}),
        (("--out-dir",), {"type": Path}), (("--tasks",), {}),
        (("--tracks",), {"default": ",".join(models.ALL_TRACKS)}),
        (("--model",), {"default": "claude-opus-5-5"}), (("--agents",), {"type": int}),
        (("--timeout-s",), {"type": float}), (("--dry-run",), {"action": "store_true"}),
        (("--mock-exec",), {"action": "store_true"}), (("--claude-bin",), {"default": "claude"}),
        (("--sgp-bin",), {"default": "sgp"}), (("--server-bin",), {"default": "sace-server"}),
        (("--keep",), {"action": "store_true"}),
    ):
        parser.add_argument(*flags, **kw)
    args = parser.parse_args(argv)
    if args.agents is not None and args.agents < 1:
        parser.error("--agents must be >= 1")
    if args.timeout_s is not None and args.timeout_s <= 0:
        parser.error("--timeout-s must be > 0")
    tracks = tuple(part.strip() for part in args.tracks.split(",") if part.strip())
    if not tracks or any(track not in models.ALL_TRACKS for track in tracks):
        parser.error(f"--tracks must be chosen from {', '.join(models.ALL_TRACKS)}")
    if not args.dry_run and args.out_dir is None:
        parser.error("--out-dir is required unless --dry-run is set")
    return DriverOptions(
        runner=args.runner, out_dir=args.out_dir, tasks=args.tasks, tracks=tracks,
        model=args.model, agents=args.agents, timeout_s=args.timeout_s,
        dry_run=args.dry_run, mock_exec=args.mock_exec, claude_bin=args.claude_bin,
        sgp_bin=args.sgp_bin, server_bin=args.server_bin, keep=args.keep,
    )


def main(
    argv: list[str] | None = None, *, env: Mapping[str, str] | None = None,
    fs_type_fn: FsTypeFn | None = None, require_tmpfs: bool | None = None,
    agent_executor: Executor | None = None, runner_executor: Executor | None = None,
    token_minter: TokenMinter | None = None, use_runuser: bool | None = None,
) -> int:
    try:
        options = parse_options(argv)
    except SystemExit as exc:
        return int(exc.code) if isinstance(exc.code, int) else 2

    enforce_tmpfs = (
        require_tmpfs if require_tmpfs is not None
        else (True if not options.mock_exec else sys.platform.startswith("linux"))
    )
    try:
        validated = validate_environment(env, require_tmpfs=enforce_tmpfs, fs_type_fn=fs_type_fn)
        bundles = load_bundles(options.tasks, validated.oracle_dir)
    except (IsolationError, ValueError, OSError, json.JSONDecodeError) as error:
        print(f"aws_runner: {error}", file=sys.stderr)
        return 2

    if options.dry_run:
        for bundle in bundles:
            agents = options.agents if options.agents is not None else bundle.agents
            print(f"{bundle.task_id}\t{bundle.title}\t{agents}")
        return 0

    try:
        driver = AwsIsolatedDriver(
            validated, options, agent_executor=agent_executor, runner_executor=runner_executor,
            token_minter=token_minter, use_runuser=use_runuser,
        )
        report, run_out_dir = driver.execute(bundles)
    except (IsolationError, runners.EvalError, ValueError, OSError) as error:
        print(f"aws_runner: {error}", file=sys.stderr)
        return 2

    print(f"[aws-runner] wrote {run_out_dir / 'results.json'}", file=sys.stderr)
    all_passed = all(
        track.error is None and track.tasks_total > 0 and track.tasks_passed == track.tasks_total
        and all(agent.success for agent in track.agents)
        for track in report.tracks
    )
    return 0 if all_passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
