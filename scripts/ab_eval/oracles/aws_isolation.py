"""Credential brokering, principal isolation, and environment validation for AWS evals (Issue #354).

Extracted from `aws_runner.py` so both modules stay concise, auditable, and well under 800 lines.
Stdlib only (plus `ab_eval.runners`).
"""
from __future__ import annotations

import hmac, http.client, json, os, pwd, re, secrets, shutil, stat, subprocess, sys
import threading, time, urllib.parse
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path, PurePosixPath
from typing import Callable, Mapping

_SCRIPTS_DIR = Path(__file__).resolve().parents[2]
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))

from ab_eval import runners

REQUIRED_ENV_VARS: tuple[str, ...] = (
    "SACE_SECRET_DIR", "SACE_ORACLE_DIR", "SACE_AGENT_USER",
    "SACE_RUNNER_USER", "SACE_TOKEN_FILE", "SACE_URL",
)
FORBIDDEN_AGENT_ENV_KEYS: frozenset[str] = frozenset({
    "SACE_SECRET_DIR", "SACE_ORACLE_DIR", "SACE_TOKEN_FILE", "SACE_TOKEN",
    "SACE_RUNNER_USER", "SACE_AGENT_USER", "SACE_SERVER_USER",
    "SACE_SERVER_DATA_DIR", "OPENAI_API_KEY", "SSM_SECRET_PREFIX", "RESULTS_URI",
})

_USERNAME_RE = re.compile(r"^[a-z_][a-z0-9_-]*\$?$")
_MAX_BROKER_BODY_BYTES = 32 * 1024 * 1024
_SAFE_ROOT_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
_TOOLCHAIN_CARGO_BIN = "/opt/sace-bench/toolchain/cargo/bin"
_TOOLCHAIN_RUSTUP_HOME = Path("/opt/sace-bench/toolchain/rustup")
_DEFAULT_AGENT_PATH = f"{_TOOLCHAIN_CARGO_BIN}:/usr/local/bin:/usr/bin:/bin"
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


Executor = Callable[[CommandInvocation], CommandOutcome]
TokenMinter = Callable[[str, str], str]
FsTypeFn = Callable[[Path], str | None]
UidLookupFn = Callable[[str], int | None]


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


def lookup_uid(username: str) -> int | None:
    """Return the numeric UID for `username`, or None if absent on this host."""
    try:
        return pwd.getpwnam(username).pw_uid
    except KeyError:
        return None


def _validate_username(
    name: str, label: str, *, forbid_root: bool = False, uid_lookup_fn: UidLookupFn | None = None,
) -> str:
    if not _USERNAME_RE.fullmatch(name):
        raise IsolationError(f"{label} is not a valid Unix username: {name!r}")
    if forbid_root and name == "root":
        raise IsolationError(f"{label} must not be root")
    if forbid_root:
        uid = uid_lookup_fn(name) if uid_lookup_fn is not None else lookup_uid(name)
        if uid == 0:
            raise IsolationError(f"{label} must not resolve to UID 0: {name!r}")
    return name


def _require_private_dir(path: Path, label: str, *, forbidden_uid: int | None = None) -> os.stat_result:
    try:
        info = os.lstat(path)
    except OSError as error:
        raise IsolationError(f"{label} does not exist or cannot be stated: {path}") from error
    if stat.S_ISLNK(info.st_mode) or not stat.S_ISDIR(info.st_mode):
        raise IsolationError(f"{label} must be a real directory (not symlink): {path}")
    if (mode := stat.S_IMODE(info.st_mode)) != 0o700:
        raise IsolationError(f"{label} must have mode 0700 (got {mode:04o}): {path}")
    if forbidden_uid is not None and info.st_uid == forbidden_uid:
        raise IsolationError(f"{label} must not be owned by agent UID {forbidden_uid}: {path}")
    return info


def _read_private_secret(path: Path, label: str, *, forbidden_uid: int | None = None) -> str:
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
        if forbidden_uid is not None and info.st_uid == forbidden_uid:
            raise IsolationError(f"{label} must not be owned by agent UID {forbidden_uid}: {path}")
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
    forbidden_uid: int | None = None,
) -> tuple[str, str | None]:
    """Validate `SACE_SECRET_DIR` lives on tmpfs with strict 0700/0600 secret hygiene."""
    _require_private_dir(secret_dir, "SACE_SECRET_DIR", forbidden_uid=forbidden_uid)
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
            if forbidden_uid is not None and info.st_uid == forbidden_uid:
                raise IsolationError(
                    f"SACE_SECRET_DIR entry {entry.name!r} must not be owned by agent UID {forbidden_uid}"
                )
    anthropic_key = _read_private_secret(
        secret_dir / "ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY", forbidden_uid=forbidden_uid
    )
    openai_path = secret_dir / "OPENAI_API_KEY"
    openai_key = (
        _read_private_secret(openai_path, "OPENAI_API_KEY", forbidden_uid=forbidden_uid)
        if os.path.lexists(openai_path) else None
    )
    return anthropic_key, openai_key


def validate_environment(
    env: Mapping[str, str] | None = None, *, require_tmpfs: bool = True,
    fs_type_fn: FsTypeFn | None = None, uid_lookup_fn: UidLookupFn | None = None,
) -> ValidatedEnv:
    """Validate the full `run-benchmark.sh` environment contract fail-closed."""
    source = os.environ if env is None else env
    missing = [key for key in REQUIRED_ENV_VARS if not (source.get(key) or "").strip()]
    if missing:
        raise IsolationError("missing required environment variable(s): " + ", ".join(missing))

    agent_user = _validate_username(
        source["SACE_AGENT_USER"].strip(), "SACE_AGENT_USER", forbid_root=True, uid_lookup_fn=uid_lookup_fn
    )
    runner_user = _validate_username(
        source["SACE_RUNNER_USER"].strip(), "SACE_RUNNER_USER", forbid_root=True, uid_lookup_fn=uid_lookup_fn
    )
    if agent_user == runner_user:
        raise IsolationError("SACE_AGENT_USER and SACE_RUNNER_USER must be distinct principals")
    agent_uid = uid_lookup_fn(agent_user) if uid_lookup_fn is not None else lookup_uid(agent_user)
    runner_uid = uid_lookup_fn(runner_user) if uid_lookup_fn is not None else lookup_uid(runner_user)
    if agent_uid is not None and runner_uid is not None and agent_uid == runner_uid:
        raise IsolationError("SACE_AGENT_USER and SACE_RUNNER_USER must not share the same UID")
    server_user = _validate_username(
        (source.get("SACE_SERVER_USER") or "bench-server").strip(),
        "SACE_SERVER_USER", forbid_root=True, uid_lookup_fn=uid_lookup_fn,
    )
    sace_url = source["SACE_URL"].strip()
    try:
        sace_origin, sace_repo = runners.sgp_server_address(sace_url)
    except runners.EvalError as error:
        raise IsolationError(f"invalid SACE_URL: {error}") from error

    secret_dir, oracle_dir = Path(source["SACE_SECRET_DIR"].strip()), Path(source["SACE_ORACLE_DIR"].strip())
    token_file = Path(source["SACE_TOKEN_FILE"].strip())
    server_data_dir = Path((source.get("SACE_SERVER_DATA_DIR") or _DEFAULT_SERVER_DATA_DIR).strip())

    _require_private_dir(oracle_dir, "SACE_ORACLE_DIR", forbidden_uid=agent_uid)
    admin_token = _read_private_secret(token_file, "SACE_TOKEN_FILE", forbidden_uid=agent_uid)
    anthropic_key, openai_key = validate_secret_dir(
        secret_dir, require_tmpfs=require_tmpfs, fs_type_fn=fs_type_fn, forbidden_uid=agent_uid,
    )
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


def _has_control_char(value: str) -> bool:
    return any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value)


def _is_safe_v1_path(path: str) -> bool:
    if not path.startswith("/v1/") or "\\" in path or "%" in path or "//" in path or _has_control_char(path):
        return False
    if any(seg in {".", ".."} for seg in path.split("/")) or ".." in PurePosixPath(path).parts:
        return False
    return True


def validate_broker_target(raw_target: str) -> str | None:
    """Validate an incoming HTTP target against strict `/v1/` allowlist rules.

    Rejects percent-encoding (`%`), backslashes (`\\`), control chars, scheme/authority,
    and dot-segment traversals in both raw and iteratively-unquoted forms.
    """
    if not raw_target or _has_control_char(raw_target) or raw_target.startswith("//"):
        return None
    parsed = urllib.parse.urlsplit(raw_target)
    if parsed.scheme or parsed.netloc or parsed.fragment or not _is_safe_v1_path(parsed.path):
        return None
    decoded = parsed.path
    for _ in range(8):
        next_decoded = urllib.parse.unquote(decoded)
        if next_decoded == decoded:
            break
        decoded = next_decoded
    if not _is_safe_v1_path(decoded) or (parsed.query and _has_control_char(parsed.query)):
        return None
    return parsed.path + (f"?{parsed.query}" if parsed.query else "")


class CredentialBroker:
    """Loopback-only HTTP broker keeping real Anthropic credentials out of `bench-agent`."""

    def __init__(
        self, anthropic_api_key: str, *, upstream_url: str = "https://api.anthropic.com",
        timeout_s: float = 120.0,
    ) -> None:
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
                target = validate_broker_target(self.path)
                if target is None:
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


def resolve_toolchain_path(base_path: str | None = None) -> str:
    """Return a PATH with `/opt/sace-bench/toolchain/cargo/bin` prepended if absent."""
    raw = base_path if base_path is not None else (os.environ.get("PATH") or _DEFAULT_AGENT_PATH)
    entries = [entry for entry in raw.split(os.pathsep) if entry]
    if _TOOLCHAIN_CARGO_BIN not in entries:
        entries.insert(0, _TOOLCHAIN_CARGO_BIN)
    return os.pathsep.join(entries)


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
    argv, proc_env = build_user_command(
        invocation.argv, user=invocation.user, env=invocation.env, use_runuser=use_runuser
    )
    start = time.monotonic()
    try:
        proc = subprocess.run(
            argv, cwd=invocation.cwd, env=proc_env, capture_output=True,
            encoding="utf-8", errors="replace", timeout=invocation.timeout_s, check=False,
        )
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
        "PATH": base_path if base_path is not None else resolve_toolchain_path(),
        "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
    }
    for key in ("RUSTUP_HOME", "CARGO_HOME", "RUSTUP_TOOLCHAIN"):
        if value := os.environ.get(key):
            env[key] = value
    if "RUSTUP_HOME" not in env and _TOOLCHAIN_RUSTUP_HOME.is_dir():
        env["RUSTUP_HOME"] = str(_TOOLCHAIN_RUSTUP_HOME)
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
        "PATH": base_path if base_path is not None else resolve_toolchain_path(),
        "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8", "SACE_ORACLE_DIR": str(oracle_dir),
    }
    for key in ("RUSTUP_HOME", "CARGO_HOME", "RUSTUP_TOOLCHAIN", "ORACLE_TSC"):
        if value := os.environ.get(key):
            env[key] = value
    if "RUSTUP_HOME" not in env and _TOOLCHAIN_RUSTUP_HOME.is_dir():
        env["RUSTUP_HOME"] = str(_TOOLCHAIN_RUSTUP_HOME)
    if "ORACLE_TSC" not in env:
        local = _SCRIPTS_DIR.parent / "adapters" / "ts" / "node_modules" / ".bin"
        if (compiler := shutil.which("tsc") or shutil.which("tsc", path=str(local))) is not None:
            env["ORACLE_TSC"] = str(Path(compiler).resolve())
    return env
