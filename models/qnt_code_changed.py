#!/usr/bin/env python3
"""Exit 0 when a Quint (.qnt) file has non-comment changes vs a Git base ref, else 1."""

from __future__ import annotations

import subprocess
import sys


def strip_quint_comments(src: str) -> str:
    """Strip // and /* ... */ comments outside string literals and normalize blank lines."""
    out: list[str] = []
    i, n = 0, len(src)
    in_str = False
    while i < n:
        ch = src[i]
        if in_str:
            out.append(ch)
            if ch == "\\" and i + 1 < n:
                out.append(src[i + 1])
                i += 2
                continue
            if ch == '"':
                in_str = False
            i += 1
        elif ch == '"':
            in_str = True
            out.append(ch)
            i += 1
        elif ch == "/" and i + 1 < n and src[i + 1] == "/":
            i += 2
            while i < n and src[i] != "\n":
                i += 1
        elif ch == "/" and i + 1 < n and src[i + 1] == "*":
            i += 2
            while i + 1 < n and not (src[i] == "*" and src[i + 1] == "/"):
                i += 1
            i = i + 2 if i + 1 < n else n
        else:
            out.append(ch)
            i += 1
    lines = [line.strip() for line in "".join(out).splitlines()]
    return "\n".join(line for line in lines if line)


def has_code_diff(base_ref: str, path: str) -> bool:
    """Return True if path is new or its comment-stripped content differs from base_ref."""
    prefix = subprocess.check_output(["git", "rev-parse", "--show-prefix"], text=True).strip()
    git_path = f"{prefix}{path}" if not path.startswith(prefix) else path
    probe = subprocess.run(
        ["git", "cat-file", "-e", f"{base_ref}:{git_path}"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if probe.returncode != 0:
        return True
    old = subprocess.check_output(["git", "show", f"{base_ref}:{git_path}"], text=True)
    with open(path, encoding="utf-8") as fh:
        new = fh.read()
    return strip_quint_comments(old) != strip_quint_comments(new)


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        return 0
    return 0 if has_code_diff(argv[1], argv[2]) else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
