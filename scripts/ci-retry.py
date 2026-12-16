#!/usr/bin/env python3
"""Retry a command on non-zero exit with a fixed delay.

Usage:
    python3 scripts/ci-retry.py [--max-retries N] [--delay S] [--label NAME] [--] <command> [args...]

Environment overrides:
    CI_RETRY_MAX   - maximum retries after the initial attempt (default: 3)
    CI_RETRY_DELAY - seconds to wait before each retry (default: 5)
    CI_RETRY_LABEL - short display label for log annotations (default: <command>)
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import time
from collections.abc import Sequence


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def parse_env_int(name: str, default: int) -> int:
    raw = os.environ.get(name)
    if raw is None or raw == "":
        return default
    try:
        value = int(raw)
    except ValueError as exc:
        raise SystemExit(f"ci-retry: {name} must be an integer, got {raw!r}") from exc
    if value < 0:
        raise SystemExit(f"ci-retry: {name} must be non-negative, got {value}")
    return value


def parse_env_float(name: str, default: float) -> float:
    raw = os.environ.get(name)
    if raw is None or raw == "":
        return default
    try:
        value = float(raw)
    except ValueError as exc:
        raise SystemExit(f"ci-retry: {name} must be a number, got {raw!r}") from exc
    if value < 0:
        raise SystemExit(f"ci-retry: {name} must be non-negative, got {value}")
    return value


def parse_args(argv: Sequence[str]) -> tuple[int, float, str | None, list[str]]:
    max_retries = parse_env_int("CI_RETRY_MAX", 3)
    delay_secs = parse_env_float("CI_RETRY_DELAY", 5.0)
    label = os.environ.get("CI_RETRY_LABEL") or None

    idx = 0
    while idx < len(argv):
        arg = argv[idx]
        if arg == "--":
            idx += 1
            break
        if arg in ("-h", "--help"):
            print(__doc__.strip())
            raise SystemExit(0)
        if arg == "--max-retries":
            if idx + 1 >= len(argv):
                raise SystemExit("ci-retry: --max-retries requires a value")
            max_retries = int(argv[idx + 1])
            if max_retries < 0:
                raise SystemExit("ci-retry: --max-retries must be non-negative")
            idx += 2
            continue
        if arg == "--delay":
            if idx + 1 >= len(argv):
                raise SystemExit("ci-retry: --delay requires a value")
            delay_secs = float(argv[idx + 1])
            if delay_secs < 0:
                raise SystemExit("ci-retry: --delay must be non-negative")
            idx += 2
            continue
        if arg == "--label":
            if idx + 1 >= len(argv):
                raise SystemExit("ci-retry: --label requires a value")
            label = argv[idx + 1]
            idx += 2
            continue
        # First non-option token begins the target command; pass all remaining
        # tokens through verbatim so target flags are never parsed here.
        break

    command = list(argv[idx:])
    if not command:
        sys.stderr.write(
            "Usage: ci-retry.py [--max-retries N] [--delay S] [--label NAME] [--] <command> [args...]\n"
        )
        raise SystemExit(2)

    return max_retries, delay_secs, label or command[0], command


def resolve_command(command: list[str]) -> list[str]:
    # Resolve .cmd/.bat/.exe shims on Windows so tools like pnpm run without shell=True.
    resolved = shutil.which(command[0])
    if resolved:
        return [resolved, *command[1:]]
    return command


def format_delay(seconds: float) -> str:
    return str(int(seconds)) if seconds.is_integer() else f"{seconds:g}"


def main(argv: Sequence[str]) -> int:
    configure_stdio()
    max_retries, delay_secs, label, command = parse_args(argv)
    resolved = resolve_command(command)

    retry = 0
    delay_text = format_delay(delay_secs)

    while True:
        try:
            proc = subprocess.run(resolved, check=False)
            status = proc.returncode
            detail = f"exit {status}"
        except FileNotFoundError:
            status = 127
            detail = f"exit 127: command not found: {command[0]}"
        except OSError as exc:
            status = 1
            detail = f"exit 1: {exc}"

        if status == 0:
            return 0

        if retry >= max_retries:
            sys.stderr.write(
                f"::error::Command '{label}' failed after {retry + 1} attempts ({detail})\n"
            )
            sys.stderr.flush()
            return status

        retry += 1
        sys.stderr.write(
            f"::warning::Command '{label}' failed ({detail}); "
            f"retrying in {delay_text}s (retry {retry}/{max_retries})\n"
        )
        sys.stderr.flush()
        time.sleep(delay_secs)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
