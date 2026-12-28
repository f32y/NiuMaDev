"""Shared git-tag release version helpers for publish, release, and packaging scripts."""

from __future__ import annotations

import re
import subprocess
from pathlib import Path

TAG_VERSION_RE = re.compile(
    r"^v(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)$"
)
DECORATION_TAG_PREFIX = "tag: refs/tags/"


def _run_git(*args: str, cwd: Path) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise RuntimeError(f"git {' '.join(args)} failed: {detail}")
    return proc.stdout


def parse_tag_version(tag: str) -> tuple[int, int, int] | None:
    match = TAG_VERSION_RE.match(tag.strip())
    if not match:
        return None
    return (
        int(match.group("major")),
        int(match.group("minor")),
        int(match.group("patch")),
    )


def find_latest_release_tag(repo_root: Path, ref: str = "HEAD") -> tuple[str, int]:
    """Find the nearest reachable `vx.y.z` tag on `ref` and its commit distance."""
    merged_tags = [
        line.strip()
        for line in _run_git("tag", "--merged", ref, cwd=repo_root).splitlines()
        if line.strip()
    ]
    valid_tags = {
        tag: parsed for tag in merged_tags if (parsed := parse_tag_version(tag)) is not None
    }
    if not valid_tags:
        raise RuntimeError(
            f"no reachable vx.y.z tag found on {ref} "
            "(ensure git tags are fetched, e.g. `git fetch --tags`, or pass --version)"
        )

    if len(valid_tags) <= 32:
        candidates = list(valid_tags.keys())
    else:
        candidates = []
        seen: set[str] = set()
        log_out = _run_git(
            "log",
            "--simplify-by-decoration",
            "--topo-order",
            "--decorate=full",
            "--format=%D",
            ref,
            cwd=repo_root,
        )
        for line in log_out.splitlines():
            for part in line.split(", "):
                part = part.strip()
                if not part.startswith(DECORATION_TAG_PREFIX):
                    continue
                tag = part[len(DECORATION_TAG_PREFIX) :]
                if tag in valid_tags and tag not in seen:
                    seen.add(tag)
                    candidates.append(tag)
            if len(candidates) >= 32:
                break
        if not candidates:
            candidates = list(valid_tags.keys())

    best_tag: str | None = None
    best_key: tuple[int, int, int, int] | None = None
    best_count = 0

    for tag in candidates:
        count = int(
            _run_git("rev-list", "--count", f"refs/tags/{tag}..{ref}", cwd=repo_root).strip()
        )
        major, minor, patch = valid_tags[tag]
        rank_key = (count, -major, -minor, -patch)
        if best_key is None or rank_key < best_key:
            best_key = rank_key
            best_tag = tag
            best_count = count

    assert best_tag is not None
    return best_tag, best_count


def resolve_version_from_git_tag(repo_root: Path, ref: str = "HEAD") -> str:
    """Return the `x.y.z` SemVer string from the nearest reachable `vx.y.z` tag on `ref`."""
    tag, _ = find_latest_release_tag(repo_root, ref=ref)
    return tag.removeprefix("v")
