"""Shared git-tag release version helpers for publish, release, and packaging scripts."""

from __future__ import annotations

from dataclasses import dataclass
import os
import re
import shutil
import subprocess
from pathlib import Path

DEV_BUILD_VERSION = "0.1.0"
DEV_BUILD_TAG = "dev"
DEV_BUILD_LABEL = "Dev Build"

TAG_VERSION_RE = re.compile(
    r"^v(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)$"
)
DECORATION_TAG_PREFIX = "tag: refs/tags/"


@dataclass(frozen=True)
class BuildVersion:
    """Resolved build version metadata shared across packaging scripts."""

    version: str
    tag: str
    inject_version: str | None
    is_dev: bool
    source: str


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


def find_exact_release_tag(repo_root: Path, ref: str = "HEAD") -> str | None:
    """Return the highest `vx.y.z` tag pointing directly at `ref`, or `None`."""
    try:
        stdout = _run_git("tag", "--points-at", ref, cwd=repo_root)
    except (OSError, RuntimeError):
        return None

    best_tag: str | None = None
    best_version: tuple[int, int, int] | None = None
    for line in stdout.splitlines():
        tag = line.strip()
        parsed = parse_tag_version(tag)
        if parsed is None:
            continue
        if best_version is None or parsed > best_version:
            best_version = parsed
            best_tag = tag
    return best_tag


def resolve_build_version(
    repo_root: Path,
    *,
    explicit_version: str = "",
    explicit_tag: str = "",
    ref: str = "HEAD",
) -> BuildVersion:
    """Resolve build version from explicit override, exact `HEAD` tag, or dev fallback."""
    clean_explicit_version = explicit_version.strip()
    clean_explicit_tag = explicit_tag.strip()

    if clean_explicit_version:
        clean_version = clean_explicit_version.removeprefix("v")
        if not clean_version:
            raise ValueError("--version must not be empty")
        tag = clean_explicit_tag or f"v{clean_version}"
        return BuildVersion(
            version=clean_version,
            tag=tag,
            inject_version=clean_version,
            is_dev=False,
            source="--version",
        )

    exact_tag = find_exact_release_tag(repo_root, ref=ref)
    if exact_tag is not None:
        clean_version = exact_tag.removeprefix("v")
        tag = clean_explicit_tag or exact_tag
        return BuildVersion(
            version=clean_version,
            tag=tag,
            inject_version=clean_version,
            is_dev=False,
            source=f"HEAD tag {exact_tag}",
        )

    tag = clean_explicit_tag or DEV_BUILD_TAG
    return BuildVersion(
        version=DEV_BUILD_VERSION,
        tag=tag,
        inject_version=None,
        is_dev=True,
        source="dev (no vx.y.z tag on HEAD)",
    )


def cargo_profile_args(
    profile: str,
    *,
    locked: bool = False,
    offline: bool = False,
) -> list[str]:
    """Build Cargo profile and lock/offline flags shared by desktop packaging scripts."""
    args: list[str] = []
    if profile == "release":
        args.append("--release")
    elif profile != "debug":
        args.extend(["--profile", profile])
    if locked:
        args.append("--locked")
    if offline:
        args.append("--offline")
    return args


def prepare_cargo_env(
    build_version: BuildVersion,
    *,
    extra_env: dict[str, str] | None = None,
) -> dict[str, str]:
    """Prepare Cargo build environment with `NIUMADEV_VERSION` set only for versioned builds."""
    env = dict(os.environ)
    if extra_env:
        env.update(extra_env)
    if build_version.inject_version is not None:
        env["NIUMADEV_VERSION"] = build_version.inject_version
    else:
        # Drop inherited values so untagged local builds never stamp a stale release version.
        env.pop("NIUMADEV_VERSION", None)
    return env


def run_cargo_build(
    cargo_args: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
) -> int:
    """Invoke `cargo` with the given arguments and return its exit code."""
    print(f"Running: cargo {' '.join(cargo_args)}")
    cargo = shutil.which("cargo", path=env.get("PATH")) or "cargo"
    proc = subprocess.run([cargo, *cargo_args], cwd=cwd, env=env, check=False)
    return proc.returncode
