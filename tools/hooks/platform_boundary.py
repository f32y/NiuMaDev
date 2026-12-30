#!/usr/bin/env python3
"""Enforce platform code and OS-SDK dependency boundaries outside nmd_platform.

Prevents new platform-gated conditionals (`target_os`, `target_family`,
`cfg(windows)`, `cfg(unix)`, `std::os::*`) and OS-SDK Cargo dependencies from
leaking into crates outside `crates/platform`. Existing untouched files are
tracked in `platform_boundary_allowlist.json` as a monotonic ratchet: counts
may shrink as crates migrate into `nmd_platform`, but never increase.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
ALLOWLIST_PATH = Path(__file__).resolve().with_name("platform_boundary_allowlist.json")

# Matches platform-gated Rust syntax on non-comment code segments.
PLATFORM_CFG_RE = re.compile(
    r"\btarget_os\b"
    r"|\btarget_family\b"
    r"|\bcfg(?:_attr)?\s*\([^)]*\b(?:windows|unix)\b"
    r"|\bcfg!\s*\([^)]*\b(?:windows|unix|macos|linux|ios)\b"
    r"|\bstd::os::(?:windows|unix|macos|linux|ios)\b"
)

# Matches Cargo target-conditional dependency table headers.
CARGO_TARGET_DEP_RE = re.compile(
    r"^\s*\[target\.[^\]]+\.(?:dev-|build-)?dependencies\]"
)

# Matches direct OS-SDK dependency declarations (`crate = ...` or `crate.workspace = true`).
OS_SDK_CRATE_RE = re.compile(
    r"^\s*(?P<crate>"
    r"windows(?:-(?:sys|core(?:-[0-9]+)?|registry))?"
    r"|libc"
    r"|mach2"
    r"|objc2(?:-[a-z0-9-]+)?"
    r"|core-(?:foundation|graphics|text)"
    r"|security-framework"
    r"|webview2-com"
    r"|embed-resource"
    r"|winres"
    r")(?:\.[a-z0-9_-]+)?\s*="
)


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def normalize_rel_path(path: Path) -> str:
    return path.resolve().relative_to(REPO_ROOT).as_posix()


def is_excluded_path(rel_path: str) -> bool:
    return (
        rel_path.startswith("crates/platform/")
        or rel_path.startswith("crates/platform_desktop/")
        or not rel_path.startswith("crates/")
    )


def strip_rust_comments_for_line(line: str, block_depth: int) -> tuple[str, int]:
    """Strip Rust `//` and nested `/* ... */` comments while preserving string scanning."""
    out: list[str] = []
    in_string = False
    escaped = False
    idx = 0
    length = len(line)

    while idx < length:
        ch = line[idx]
        nxt = line[idx + 1] if idx + 1 < length else ""

        if block_depth > 0:
            if ch == "/" and nxt == "*":
                block_depth += 1
                idx += 2
            elif ch == "*" and nxt == "/":
                block_depth -= 1
                idx += 2
            else:
                idx += 1
            continue

        if in_string:
            out.append(ch)
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_string = False
            idx += 1
            continue

        if ch == "/" and nxt == "/":
            break
        if ch == "/" and nxt == "*":
            block_depth = 1
            idx += 2
            continue
        if ch == '"':
            in_string = True
        out.append(ch)
        idx += 1

    return "".join(out), block_depth


def scan_rust_file(path: Path) -> list[tuple[int, str]]:
    """Return `(line_number, line_text)` hits for platform-gated Rust code."""
    hits: list[tuple[int, str]] = []
    text = path.read_text(encoding="utf-8", errors="replace")
    block_depth = 0

    for line_no, raw_line in enumerate(text.splitlines(), start=1):
        code, block_depth = strip_rust_comments_for_line(raw_line, block_depth)
        if PLATFORM_CFG_RE.search(code):
            hits.append((line_no, raw_line.strip()))

    return hits


def scan_cargo_toml(path: Path) -> tuple[int, list[str]]:
    """Return `(target_section_count, sorted_os_sdk_crates)` for a Cargo.toml."""
    text = path.read_text(encoding="utf-8", errors="replace")
    target_sections = 0
    os_crates: set[str] = set()

    for raw_line in text.splitlines():
        line = raw_line.split("#", 1)[0]
        if CARGO_TARGET_DEP_RE.match(line):
            target_sections += 1
            continue
        dep_match = OS_SDK_CRATE_RE.match(line)
        if dep_match:
            os_crates.add(dep_match.group("crate"))

    return target_sections, sorted(os_crates)


def git_staged_paths() -> list[str]:
    proc = subprocess.run(
        ["git", "diff", "--cached", "--name-only", "-z", "--diff-filter=ACMR"],
        cwd=REPO_ROOT,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(err or f"git diff exited with {proc.returncode}")
    raw = proc.stdout.decode("utf-8", errors="replace")
    return [entry.replace("\\", "/") for entry in raw.split("\0") if entry]


def all_crate_files() -> list[str]:
    results: list[str] = []
    crates_dir = REPO_ROOT / "crates"
    for path in sorted(crates_dir.rglob("*")):
        if not path.is_file():
            continue
        if path.name != "Cargo.toml" and path.suffix != ".rs":
            continue
        rel = normalize_rel_path(path)
        if is_excluded_path(rel):
            continue
        results.append(rel)
    return results


def load_allowlist() -> dict:
    if not ALLOWLIST_PATH.is_file():
        return {"cargo_allowlist": {}, "source_allowlist": {}}
    return json.loads(ALLOWLIST_PATH.read_text(encoding="utf-8"))


def build_current_baseline() -> dict:
    cargo_allowlist: dict[str, dict[str, object]] = {}
    source_allowlist: dict[str, int] = {}

    for rel in all_crate_files():
        full = REPO_ROOT / rel
        if rel.endswith("/Cargo.toml"):
            target_sections, os_crates = scan_cargo_toml(full)
            if target_sections > 0 or os_crates:
                cargo_allowlist[rel] = {
                    "max_target_sections": target_sections,
                    "allowed_os_crates": os_crates,
                }
        elif rel.endswith(".rs"):
            hits = scan_rust_file(full)
            if hits:
                source_allowlist[rel] = len(hits)

    return {
        "cargo_allowlist": cargo_allowlist,
        "source_allowlist": source_allowlist,
    }


def check_paths(paths: list[str], allowlist: dict) -> list[str]:
    cargo_rules: dict[str, dict] = allowlist.get("cargo_allowlist", {})
    source_rules: dict[str, int] = allowlist.get("source_allowlist", {})
    errors: list[str] = []

    for rel in paths:
        if is_excluded_path(rel):
            continue
        full = REPO_ROOT / rel
        if not full.is_file():
            continue

        if rel.endswith("/Cargo.toml"):
            target_sections, os_crates = scan_cargo_toml(full)
            rule = cargo_rules.get(rel)
            max_sections = int(rule.get("max_target_sections", 0)) if rule else 0
            allowed_crates = set(rule.get("allowed_os_crates", [])) if rule else set()

            if target_sections > max_sections:
                errors.append(
                    f"{rel}: has {target_sections} [target.'...'.*dependencies] section(s) "
                    f"(allowed: {max_sections}); move platform dependencies into crates/platform"
                )
            disallowed_crates = sorted(set(os_crates) - allowed_crates)
            if disallowed_crates:
                errors.append(
                    f"{rel}: disallowed OS-SDK dependencies {disallowed_crates}; "
                    "route OS integrations through nmd_platform"
                )
        elif rel.endswith(".rs"):
            hits = scan_rust_file(full)
            max_hits = int(source_rules.get(rel, 0))
            if len(hits) > max_hits:
                preview = "; ".join(f"L{ln}: {txt}" for ln, txt in hits[:5])
                suffix = f" (+{len(hits) - 5} more)" if len(hits) > 5 else ""
                errors.append(
                    f"{rel}: {len(hits)} platform-gated line(s) exceeds ratchet limit {max_hits} "
                    f"({preview}{suffix}); move platform code into nmd_platform"
                )

    return errors


def main(argv: list[str]) -> int:
    configure_stdio()
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--staged", action="store_true", help="Check staged files under crates/")
    mode.add_argument("--all", action="store_true", help="Check all files under crates/")
    mode.add_argument(
        "--update-baseline",
        action="store_true",
        help="Regenerate platform_boundary_allowlist.json from current workspace state",
    )
    args = parser.parse_args(argv)

    if args.update_baseline:
        baseline = build_current_baseline()
        ALLOWLIST_PATH.write_text(
            json.dumps(baseline, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )
        total_cfg = sum(baseline["source_allowlist"].values())
        print(
            f"Updated {ALLOWLIST_PATH.name}: "
            f"{len(baseline['cargo_allowlist'])} Cargo manifests, "
            f"{len(baseline['source_allowlist'])} Rust files ({total_cfg} platform-gated lines)"
        )
        return 0

    allowlist = load_allowlist()
    paths = git_staged_paths() if args.staged else all_crate_files()
    errors = check_paths(paths, allowlist)
    if errors:
        sys.stderr.write("pre-commit: platform boundary violations\n\n")
        for err in errors:
            sys.stderr.write(f"  - {err}\n")
        sys.stderr.write(
            "\nMove new OS-specific code or dependencies into crates/platform "
            "(or nmd_platform::capabilities for platform UI behavior).\n"
        )
        return 1

    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
