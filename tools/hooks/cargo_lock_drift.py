#!/usr/bin/env python3
"""Block Cargo.lock dependency-edge downgrades caused by wide version ranges.

Cargo's targeted resolver (`cargo update -p <pkg>`) can rebind transitive crates
that declare multi-major version ranges (for example `windows-sys = ">=0.52, <=0.61"`
or `base64 = ">=0.22, <0.24"`) onto an older locked version kept alive solely by
an unrelated pinned crate (`ring` -> `windows-sys 0.52.x`, `pem` -> `base64 0.22.x`).
Subsequent manifest edits then flip those edges back to the newer version, causing
repeated lockfile churn across unrelated commits.

Run with `--staged` in pre-commit, `--check` to inspect the working tree, or
`--fix` to restore drifted edges to the newer locked version in `Cargo.lock`.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
CARGO_LOCK_PATH = REPO_ROOT / "Cargo.lock"

NAME_RE = re.compile(r'^name\s*=\s*"([^"]+)"\s*$')
VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"\s*$')
DEP_ENTRY_RE = re.compile(
    r'^(?P<indent>\s*)"(?P<crate>[A-Za-z0-9_-]+)\s+(?P<version>\d+\.\d+\.\d+[^"\s]*)'
    r'(?P<suffix>(?:\s+[^"]*)?)"(?P<tail>,?\s*)$'
)


@dataclass(frozen=True)
class LegacyVersionRule:
    crate: str
    legacy_prefix: str
    preferred_prefix: str
    allowed_dependents: frozenset[str]


@dataclass(frozen=True)
class DriftFinding:
    line_no: int
    package_name: str
    package_version: str
    crate: str
    actual_version: str
    preferred_version: str


# Keep this allowlist minimal because each entry corresponds to a transitive crate
# whose version requirement cannot yet be unified without patching upstream sources.
LEGACY_VERSION_RULES: tuple[LegacyVersionRule, ...] = (
    LegacyVersionRule(
        crate="windows-sys",
        legacy_prefix="0.52.",
        preferred_prefix="0.61.",
        allowed_dependents=frozenset({"ring"}),
    ),
    LegacyVersionRule(
        crate="base64",
        legacy_prefix="0.22.",
        preferred_prefix="0.23.",
        allowed_dependents=frozenset({"pem"}),
    ),
)


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def semver_sort_key(version: str) -> tuple[int, ...]:
    core = version.split("-", 1)[0].split("+", 1)[0]
    parts: list[int] = []
    for piece in core.split("."):
        try:
            parts.append(int(piece))
        except ValueError:
            parts.append(0)
    return tuple(parts)


def collect_locked_versions(lock_text: str) -> dict[str, list[str]]:
    """Collect every locked version for each crate declared in `Cargo.lock`."""
    versions: dict[str, list[str]] = {}
    in_pkg = False
    pkg_name: str | None = None

    for raw_line in lock_text.splitlines():
        stripped = raw_line.strip()
        if stripped == "[[package]]":
            in_pkg = True
            pkg_name = None
            continue
        if stripped.startswith("[") and stripped != "[[package]]":
            in_pkg = False
            pkg_name = None
            continue
        if not in_pkg:
            continue

        name_match = NAME_RE.match(stripped)
        if name_match:
            pkg_name = name_match.group(1)
            continue

        ver_match = VERSION_RE.match(stripped)
        if ver_match and pkg_name is not None:
            versions.setdefault(pkg_name, []).append(ver_match.group(1))
            pkg_name = None

    return versions


def resolve_active_rules(
    locked_versions: dict[str, list[str]],
    rules: tuple[LegacyVersionRule, ...] = LEGACY_VERSION_RULES,
) -> dict[str, tuple[LegacyVersionRule, str]]:
    """Return rules that currently have both legacy and preferred versions locked."""
    active: dict[str, tuple[LegacyVersionRule, str]] = {}

    for rule in rules:
        versions = locked_versions.get(rule.crate, [])
        has_legacy = any(v.startswith(rule.legacy_prefix) for v in versions)
        preferred = sorted(
            (v for v in versions if v.startswith(rule.preferred_prefix)),
            key=semver_sort_key,
        )
        if has_legacy and preferred:
            active[rule.crate] = (rule, preferred[-1])

    return active


def inspect_lock_text(
    lock_text: str,
    rules: tuple[LegacyVersionRule, ...] = LEGACY_VERSION_RULES,
) -> tuple[list[DriftFinding], str]:
    """Scan `Cargo.lock` text and return `(findings, fixed_text)`."""
    locked_versions = collect_locked_versions(lock_text)
    active_rules = resolve_active_rules(locked_versions, rules)
    if not active_rules:
        return [], lock_text

    findings: list[DriftFinding] = []
    out_lines: list[str] = []
    pkg_name = ""
    pkg_version = ""
    in_deps = False

    for line_no, line in enumerate(lock_text.splitlines(keepends=True), start=1):
        stripped = line.strip()

        if stripped == "[[package]]":
            pkg_name = ""
            pkg_version = ""
            in_deps = False
            out_lines.append(line)
            continue

        if not in_deps:
            name_match = NAME_RE.match(stripped)
            if name_match:
                pkg_name = name_match.group(1)
            else:
                ver_match = VERSION_RE.match(stripped)
                if ver_match and not pkg_version:
                    pkg_version = ver_match.group(1)
                elif stripped.startswith("dependencies = ["):
                    in_deps = not stripped.endswith("]")
            out_lines.append(line)
            continue

        if stripped == "]":
            in_deps = False
            out_lines.append(line)
            continue

        newline = "\r\n" if line.endswith("\r\n") else ("\n" if line.endswith("\n") else "")
        body = line[: len(line) - len(newline)]
        dep_match = DEP_ENTRY_RE.match(body)

        if dep_match:
            crate = dep_match.group("crate")
            version = dep_match.group("version")
            rule_pair = active_rules.get(crate)

            if (
                rule_pair is not None
                and version.startswith(rule_pair[0].legacy_prefix)
                and pkg_name not in rule_pair[0].allowed_dependents
            ):
                preferred_version = rule_pair[1]
                findings.append(
                    DriftFinding(
                        line_no=line_no,
                        package_name=pkg_name,
                        package_version=pkg_version,
                        crate=crate,
                        actual_version=version,
                        preferred_version=preferred_version,
                    )
                )
                rebuilt = (
                    f'{dep_match.group("indent")}"{crate} {preferred_version}'
                    f'{dep_match.group("suffix")}"{dep_match.group("tail")}{newline}'
                )
                out_lines.append(rebuilt)
                continue

        out_lines.append(line)

    return findings, "".join(out_lines)


def read_staged_lock() -> str | None:
    """Read `Cargo.lock` from the git index when staged, or return `None` if unstaged."""
    diff_proc = subprocess.run(
        ["git", "diff", "--cached", "--name-only", "--", "Cargo.lock"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if diff_proc.returncode != 0 or not diff_proc.stdout.strip():
        return None

    show_proc = subprocess.run(
        ["git", "show", ":Cargo.lock"],
        cwd=REPO_ROOT,
        capture_output=True,
        check=False,
    )
    if show_proc.returncode != 0:
        return None

    return show_proc.stdout.decode("utf-8")


def main(argv: list[str]) -> int:
    configure_stdio()
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--staged",
        action="store_true",
        help="Check staged Cargo.lock in the git index",
    )
    mode.add_argument(
        "--check",
        action="store_true",
        help="Check working-tree Cargo.lock",
    )
    mode.add_argument(
        "--fix",
        action="store_true",
        help="Restore drifted dependency edges in working-tree Cargo.lock",
    )
    args = parser.parse_args(argv)

    if args.staged:
        lock_text = read_staged_lock()
        if lock_text is None:
            return 0
    else:
        if not CARGO_LOCK_PATH.is_file():
            return 0
        lock_text = CARGO_LOCK_PATH.read_bytes().decode("utf-8")

    findings, fixed_text = inspect_lock_text(lock_text)
    if not findings:
        return 0

    if args.fix:
        CARGO_LOCK_PATH.write_bytes(fixed_text.encode("utf-8"))
        print(f"cargo-lock-drift: restored {len(findings)} drifted dependency edge(s) in Cargo.lock:")
        for item in findings:
            print(
                f"  - L{item.line_no}: {item.package_name} {item.package_version}: "
                f"{item.crate} {item.actual_version} -> {item.preferred_version}"
            )
        print("Run `cargo check --locked` and re-stage Cargo.lock before committing.")
        return 0

    sys.stderr.write("pre-commit: Cargo.lock legacy dependency downgrade drift detected\n\n")
    for item in findings:
        sys.stderr.write(
            f"  - Cargo.lock:{item.line_no}: {item.package_name} {item.package_version} "
            f"rebound `{item.crate}` to {item.actual_version} "
            f"(expected {item.preferred_version})\n"
        )
    sys.stderr.write(
        "\nRun `python3 tools/hooks/cargo_lock_drift.py --fix`, verify with "
        "`cargo check --locked`, then re-stage Cargo.lock.\n"
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
