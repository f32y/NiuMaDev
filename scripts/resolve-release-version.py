#!/usr/bin/env python3
"""Compute consistent Git tags and SemVer versions for stable and nightly builds.

Nightly builds derive a monotonic SemVer string from the nearest reachable
`vx.y.z` git tag on `--ref` plus the commit date and Unix timestamp:
  - If the base version is a stable release (e.g. `3.8.410`), the patch number
    increments so `3.8.410 < 3.8.411-nightly.<YYYYMMDD>.<timestamp> < 3.8.411`.
  - If the base version is already a prerelease (e.g. `3.0.0-alpha.0`), the
    nightly version is `3.0.0-nightly.<YYYYMMDD>.<timestamp>`.
"""

import argparse
import json
import re
import subprocess
from pathlib import Path

from release_version_common import resolve_version_from_git_tag

SEMVER_PARTS_RE = re.compile(
    r"^(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)"
    r"(?:-(?P<pre>[0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$"
)


def compute_nightly_version(base_version: str, commit_date: str, commit_ts: int) -> str:
    match = SEMVER_PARTS_RE.match(base_version.strip().removeprefix("v"))
    if not match:
        raise ValueError(f"invalid base SemVer: {base_version!r}")

    major = int(match.group("major"))
    minor = int(match.group("minor"))
    patch = int(match.group("patch"))
    prerelease = match.group("pre")

    if not prerelease:
        patch += 1

    return f"{major}.{minor}.{patch}-nightly.{commit_date}.{commit_ts}"


def normalize_stable_tag(tag: str) -> tuple[str, str]:
    clean_tag = tag.strip()
    version = clean_tag.removeprefix("v")
    if not SEMVER_PARTS_RE.match(version):
        raise ValueError(f"stable release tag must be SemVer, got {tag!r}")
    return clean_tag, version


def git_commit_metadata(ref: str, *, cwd: Path) -> tuple[str, int, str]:
    out = subprocess.run(
        ["git", "show", "-s", "--format=%cd %ct %h", "--date=format:%Y%m%d", ref],
        cwd=cwd,
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
    ).stdout.strip()
    commit_date, commit_ts_str, short_sha = out.split()
    return commit_date, int(commit_ts_str), short_sha[:7]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--channel", choices=["stable", "nightly"], required=True)
    parser.add_argument("--tag", default="", help="release tag for stable builds")
    parser.add_argument("--ref", default="HEAD", help="git commit ref for nightly builds")
    parser.add_argument(
        "--format",
        choices=["json", "github-output"],
        default="json",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent

    if args.channel == "stable":
        if not args.tag:
            raise SystemExit("--tag is required for --channel stable")
        tag, version = normalize_stable_tag(args.tag)
        _, commit_ts, _ = git_commit_metadata(args.ref, cwd=repo_root)
    else:
        base_version = resolve_version_from_git_tag(repo_root, ref=args.ref)
        commit_date, commit_ts, short_sha = git_commit_metadata(args.ref, cwd=repo_root)
        tag = f"nightly-{commit_date}-{short_sha}"
        version = compute_nightly_version(base_version, commit_date, commit_ts)

    payload = {
        "tag": tag,
        "version": version,
        "bundle_version": str(commit_ts),
    }

    if args.format == "github-output":
        for key, value in payload.items():
            print(f"{key}={value}")
    else:
        print(json.dumps(payload, indent=2))


if __name__ == "__main__":
    main()
