#!/usr/bin/env python3
"""Commit message validation hook for the pre-commit framework."""

from __future__ import annotations

import re
import sys
from collections.abc import Sequence
from pathlib import Path

SCISSORS_PREFIX = b"# ------------------------ >8"
ESCAPED_CONTROL_RE = re.compile(r"\\[nrt]")
TRAILER_RE = re.compile(r"^[A-Za-z][A-Za-z0-9-]+: ")
SUBJECT_RE = re.compile(
    r"^(?:feat|fix|refactor|docs|perf|test|chore|build|ci|style|revert|lint)"
    r"(?:\([a-z0-9_.-]+\))?: [a-z0-9].*$"
)
ALLOWED_ASCII_WHITESPACE = frozenset({0x09, 0x0A, 0x0B, 0x0C, 0x0D})


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def is_ascii_printable_or_space(byte_val: int) -> bool:
    return 0x20 <= byte_val <= 0x7E or byte_val in ALLOWED_ASCII_WHITESPACE


def main(argv: Sequence[str]) -> int:
    configure_stdio()
    if len(argv) < 2 or not argv[1]:
        sys.stderr.write("commit-msg: commit message file required\n")
        return 1

    raw = Path(argv[1]).read_bytes()
    if raw.endswith(b"\n"):
        raw = raw[:-1]
    raw_lines = raw.split(b"\n") if raw else []

    body_bytes: list[bytes] = []
    for raw_line in raw_lines:
        line = raw_line[:-1] if raw_line.endswith(b"\r") else raw_line
        if line.startswith(SCISSORS_PREFIX):
            break
        if line.startswith(b"#"):
            continue
        body_bytes.append(line)

    # Literal escape spellings indicate a shell passed formatting text verbatim
    # without interpreting it, leaving a malformed commit message.
    escaped_controls: list[str] = []
    for lineno, line_bytes in enumerate(body_bytes, start=1):
        decoded = line_bytes.decode("utf-8", errors="replace")
        if ESCAPED_CONTROL_RE.search(decoded):
            escaped_controls.append(f"{lineno}:{decoded}")
    if escaped_controls:
        escaped_block = "\n".join(escaped_controls)
        sys.stderr.write(
            "commit-msg: literal escaped control sequences are not allowed\n\n"
            "Use real line breaks or whitespace instead.\n\n"
            "Offending lines:\n"
            f"{escaped_block}\n"
        )
        return 1

    # Commit messages are English-only, so every byte must be printable ASCII
    # or ASCII whitespace. Checking raw bytes catches CJK text, smart quotes,
    # and dashes identically across locales.
    non_ascii: list[str] = []
    for lineno, line_bytes in enumerate(body_bytes, start=1):
        if any(not is_ascii_printable_or_space(b) for b in line_bytes):
            decoded = line_bytes.decode("utf-8", errors="replace")
            non_ascii.append(f"{lineno}:{decoded}")
    if non_ascii:
        non_ascii_block = "\n".join(non_ascii)
        sys.stderr.write(
            "commit-msg: commit messages must be written in English (ASCII only)\n\n"
            "Offending lines:\n"
            f"{non_ascii_block}\n"
        )
        return 1

    body_lines = [line.decode("ascii") for line in body_bytes]
    subject = next((line for line in body_lines if line), "")

    # 60/80 rule: keep the subject under 60 chars and wrap body lines at 80.
    # Trailer lines (Key: value) are exempt from the body wrap limit.
    if len(subject) > 60:
        sys.stderr.write(
            "commit-msg: subject exceeds 60 characters\n\n"
            "Keep the subject to a single line of at most 60 characters; put detail in\n"
            "the body.\n\n"
            f"Actual ({len(subject)} chars):\n"
            f"  {subject}\n"
        )
        return 1

    long_body: list[str] = []
    subject_seen = False
    for lineno, line in enumerate(body_lines, start=1):
        if not subject_seen:
            if line:
                subject_seen = True
                continue
        if TRAILER_RE.match(line):
            continue
        if len(line) > 80:
            long_body.append(f"{lineno}: {len(line)} chars: {line}")
    if long_body:
        long_body_block = "\n".join(long_body)
        sys.stderr.write(
            "commit-msg: body lines must be wrapped at 80 characters\n\n"
            "Offending lines:\n"
            f"{long_body_block}\n"
        )
        return 1

    if SUBJECT_RE.match(subject):
        return 0

    sys.stderr.write(
        "commit-msg: invalid commit subject\n\n"
        "Expected:\n"
        "  <type>(optional-scope): <lowercase subject>\n\n"
        "Allowed types:\n"
        "  feat, fix, refactor, docs, perf, test, chore, build, ci, style, revert, lint\n\n"
        "Examples:\n"
        "  feat(app): add titlebar token totals\n"
        "  fix(lint): suppress noisy clippy warnings\n"
        "  lint: apply cargo fmt\n\n"
        "Actual:\n"
        f"  {subject}\n"
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
