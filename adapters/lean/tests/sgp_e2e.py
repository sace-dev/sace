"""Exercise concurrent Lean edits over the SACE server's SGP endpoint."""
import argparse
from functools import partial
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from urllib import error, request


def pipeline(endpoint, token, session, op, *, tx_id=None, ok=True, **args):
    tx = {"ref": "main", "keep_tx_on_error": True}
    if tx_id is not None:
        tx["tx_id"] = tx_id
    message = {"tx": tx, "steps": [{"op": op, **args}]}
    req = request.Request(
        endpoint,
        data=json.dumps(message).encode(),
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "X-Sace-Session": session,
        },
        method="POST",
    )
    try:
        response = request.urlopen(req, timeout=30)
    except error.HTTPError as exc:
        response = exc
    with response:
        reply = json.load(response)
    assert reply.get("ok") is ok, reply
    return reply["result"]


def step(send, op, **args):
    return send(op, **args)["steps"][0]["result"]


def port_for_fixture():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def boot(server, data, port):
    process = subprocess.Popen(
        [
            server, "serve", "--data-dir", data, "--insecure-http",
            "--bind", f"127.0.0.1:{port}", "--workers", "1",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        for _ in range(100):
            assert process.poll() is None, "fixture server exited at startup"
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    return process
            except OSError:
                time.sleep(0.05)
        raise AssertionError("fixture server did not start")
    except BaseException:
        stop(process)
        raise


def stop(process):
    if process.poll() is None:
        process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def check(endpoint, token, source):
    left = partial(pipeline, endpoint, token, "lean-left")
    right = partial(pipeline, endpoint, token, "lean-right")
    outline = step(left, "read", scope="container", path="Sample.lean")["outline"]
    ids = {item["name"]: item["symbol_id"] for item in outline}
    proof_one = "theorem one : True := by\n  exact True.intro\n\n"
    proof_two = "theorem two : True := by\n  exact True.intro\n"
    left_tx = left("edit", target=ids["one"], body=proof_one)["tx_id"]
    right_tx = right("edit", target=ids["two"], body=proof_two)["tx_id"]
    step(left, "commit", tx_id=left_tx)
    rebase = step(right, "rebase", tx_id=right_tx)
    assert not rebase["conflicting_symbols"] and not rebase["conflicting_containers"], rebase
    step(right, "commit", tx_id=right_tx)
    source_after = step(left, "read", scope="file", path="Sample.lean", bodies=True)
    assert source_after["files"]["Sample.lean"] == proof_one + proof_two, source_after

    bad = left("edit", target=ids["one"],
               body="theorem one : True := by\n  exact 7\n\n")["tx_id"]
    rejected = left("commit", tx_id=bad, ok=False)["error"]["detail"]
    assert any(d["symbol_id"] == ids["one"] and d["line"] == 2
               for d in rejected.get("diagnostics", [])), rejected
    step(left, "abort", tx_id=bad)
    assert source.read_text() == "theorem one : True := by\n  trivial\n\ntheorem two : True := by\n  trivial\n"
    print("Both concurrent theorem edits committed. Lake rejected the type error at theorem one, line 2.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, type=Path)
    parser.add_argument("--adapter", required=True, type=Path)
    args = parser.parse_args()
    toolchain = Path("proofs/lean-toolchain").read_text()
    with tempfile.TemporaryDirectory(prefix="sace-lean-sgp-") as directory:
        base = Path(directory)
        data = base / "data"
        root = base / "proofs"
        root.mkdir()
        (root / "lean-toolchain").write_text(toolchain)
        (root / "lakefile.toml").write_text(
            'name = "sample"\ndefaultTargets = ["Sample"]\n\n[[lean_lib]]\nname = "Sample"\n'
        )
        source = root / "Sample.lean"
        source.write_text("theorem one : True := by\n  trivial\n\ntheorem two : True := by\n  trivial\n")
        subprocess.run(
            [args.server, "repo", "register", "--data-dir", data, "--id", "lean-fixture",
             "--root", root, "--adapter", "lean=" + json.dumps([str(args.adapter.resolve())]), "--import"],
            stdout=subprocess.DEVNULL,
            check=True,
        )
        output = subprocess.run(
            [args.server, "token", "create", "--data-dir", data, "--agent", "tester",
             "--role", "admin", "--repo", "lean-fixture"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=True,
        )
        token = json.loads(output.stdout)["token"]
        port = port_for_fixture()
        process = boot(args.server, data, port)
        try:
            check(f"http://127.0.0.1:{port}/v1/repos/lean-fixture/sgp", token, source)
        finally:
            stop(process)


if __name__ == "__main__":
    main()
