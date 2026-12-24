#!/usr/bin/env python3
"""Emit Dockerfile instructions that capture final-stage ENV into /etc/kumoba/env.json.

Parses a Dockerfile's multi-stage FROM, ARG, and ENV instructions so build-only
stage ARGs (which BuildKit exposes to RUN steps) are excluded from the captured
runtime environment while Dockerfile and base-image ENV settings are preserved.
"""

from __future__ import annotations

import json
import re
import shlex
import sys
from pathlib import Path

DIRECTIVE_RE = re.compile(r"^#\s*([A-Za-z]+)\s*=\s*(.+?)\s*$")
FROM_RE = re.compile(
    r"^(?:--[A-Za-z0-9_-]+=\S+\s+)*(\S+)(?:\s+[Aa][Ss]\s+([A-Za-z0-9._-]+))?",
)
ENV_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")


def detect_escape_char(lines: list[str]) -> str:
    for line in lines:
        stripped = line.strip()
        if not stripped.startswith("#"):
            break
        match = DIRECTIVE_RE.match(stripped)
        if not match:
            break
        key, value = match.group(1).lower(), match.group(2)
        if key == "escape" and value in ("\\", "`"):
            return value
    return "\\"


def logical_instructions(text: str) -> list[str]:
    lines = text.splitlines()
    escape = detect_escape_char(lines)
    instructions: list[str] = []
    current = ""
    continuing = False

    for raw in lines:
        stripped = raw.strip()
        if not continuing:
            if not stripped or stripped.startswith("#"):
                continue
        else:
            if not stripped or stripped.startswith("#"):
                continue

        rstripped = raw.rstrip()
        if rstripped.endswith(escape):
            part = rstripped[:-1]
            current = f"{current}{part}" if continuing else part
            continuing = True
        else:
            current = f"{current}{raw}" if continuing else raw
            instructions.append(current.strip())
            current = ""
            continuing = False

    if continuing and current.strip():
        instructions.append(current.strip())
    return instructions


def parse_arg_names(rest: str) -> list[str]:
    try:
        tokens = shlex.split(rest, posix=True)
    except ValueError:
        tokens = rest.split()
    names: list[str] = []
    for token in tokens:
        name = token.split("=", 1)[0]
        if ENV_KEY_RE.match(name):
            names.append(name)
    return names


def parse_env_names(rest: str) -> list[str]:
    rest = rest.lstrip()
    if not rest:
        return []
    # Modern form: ENV KEY=VALUE [KEY2="VAL 2" ...]
    # Legacy form: ENV KEY VALUE (first token has no unquoted '=')
    try:
        tokens = shlex.split(rest, posix=True)
    except ValueError:
        tokens = rest.split()
    if not tokens:
        return []
    first_raw = rest.split(None, 1)[0]
    if "=" not in first_raw:
        key = tokens[0]
        return [key] if ENV_KEY_RE.match(key) else []

    names: list[str] = []
    for token in tokens:
        if "=" in token:
            key = token.split("=", 1)[0]
            if ENV_KEY_RE.match(key):
                names.append(key)
    return names


def analyze_dockerfile(text: str) -> tuple[list[str], bool]:
    """Return (sorted_build_only_arg_names, drop_default_home) for the final stage."""
    stages: dict[str, tuple[set[str], set[str]]] = {}
    current_args: set[str] | None = None
    current_envs: set[str] | None = None

    for inst in logical_instructions(text):
        parts = inst.split(None, 1)
        if len(parts) < 2:
            continue
        op, rest = parts[0].upper(), parts[1].strip()
        if op == "FROM":
            match = FROM_RE.match(rest)
            if not match:
                current_args, current_envs = set(), set()
                continue
            base = match.group(1).lower()
            alias = match.group(2).lower() if match.group(2) else None
            if base in stages:
                parent_args, parent_envs = stages[base]
                current_args = set(parent_args)
                current_envs = set(parent_envs)
            else:
                current_args = set()
                current_envs = set()
            if alias:
                stages[alias] = (current_args, current_envs)
        elif current_args is not None and current_envs is not None:
            if op == "ARG":
                current_args.update(parse_arg_names(rest))
            elif op == "ENV":
                current_envs.update(parse_env_names(rest))

    if current_args is None or current_envs is None:
        return ([], True)
    build_only = sorted(current_args - current_envs)
    drop_default_home = "HOME" not in current_envs
    return (build_only, drop_default_home)


def render_snippet(dockerfile_text: str) -> str:
    excludes, drop_default_home = analyze_dockerfile(dockerfile_text)
    cmd = ["/usr/local/bin/kumoba-guest", "--write-image-env", "/etc/kumoba/env.json"]
    for name in excludes:
        cmd.extend(["--exclude", name])
    if drop_default_home:
        cmd.append("--drop-default-home")
    return f"USER 0\nRUN {json.dumps(cmd)}\n"


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print("usage: dockerfile-stage-args.py <Dockerfile>", file=sys.stderr)
        return 2
    text = Path(argv[1]).read_text(encoding="utf-8")
    sys.stdout.write(render_snippet(text))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
