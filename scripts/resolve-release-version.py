#!/usr/bin/env python3
"""Compute consistent Git tags and SemVer versions for stable and nightly builds.

Nightly builds derive a monotonic SemVer string from Cargo.toml's workspace
version plus the commit date and Unix timestamp:
  - If Cargo.toml is already a prerelease (e.g. `3.0.0-alpha.0`), the nightly
    version is `3.0.0-nightly.<YYYYMMDD>.<timestamp>` (`alpha < nightly < final`).
  - If Cargo.toml is a stable version (e.g. `3.0.0`), the patch number increments
    so `3.0.0 < 3.0.1-nightly.<YYYYMMDD>.<timestamp> < 3.0.1`.
"""

import argparse
import json
import re
import subprocess
from pathlib import Path

WORKSPACE_VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.MULTILINE)
SEMVER_PARTS_RE = re.compile(
    r"^(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)"
    r"(?:-(?P<pre>[0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$"
)


def read_workspace_version(cargo_toml: Path) -> str:
    text = cargo_toml.read_text(encoding="utf-8")
    match = WORKSPACE_VERSION_RE.search(text)
    if not match:
        raise ValueError(f"could not find workspace version in {cargo_toml}")
    return match.group(1)


def compute_nightly_version(base_version: str, commit_date: str, commit_ts: int) -> str:
    match = SEMVER_PARTS_RE.match(base_version.strip().removeprefix("v"))
    if not match:
        raise ValueError(f"invalid workspace SemVer: {base_version!r}")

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


def git_commit_metadata(ref: str) -> tuple[str, int, str]:
    out = subprocess.run(
        ["git", "show", "-s", "--format=%cd %ct %h", "--date=format:%Y%m%d", ref],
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
        "--cargo-toml",
        default="Cargo.toml",
        help="path to workspace Cargo.toml",
    )
    parser.add_argument(
        "--format",
        choices=["json", "github-output"],
        default="json",
    )
    args = parser.parse_args()

    if args.channel == "stable":
        if not args.tag:
            raise SystemExit("--tag is required for --channel stable")
        tag, version = normalize_stable_tag(args.tag)
        _, commit_ts, _ = git_commit_metadata(args.ref)
    else:
        base_version = read_workspace_version(Path(args.cargo_toml))
        commit_date, commit_ts, short_sha = git_commit_metadata(args.ref)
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
