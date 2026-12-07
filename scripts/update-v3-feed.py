#!/usr/bin/env python3
"""Create or update a v3 JSON update feed (/v3/stable.json or /v3/nightly.json).

Produces the exact `UpdateManifest` schema read by `nmt_updater::manifest`.
When an existing manifest has the same version and tag, new platform targets
are merged into its `targets` map so parallel platform jobs preserve each
other's assets.
"""

import argparse
import json
import os
import re
from datetime import datetime, timezone

SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?"
    r"(?:\+([0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?$"
)
SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")
SEGMENT_RE = re.compile(r"^[A-Za-z0-9._-]+$")


def validate_inputs(
    *,
    version: str,
    tag: str,
    target: str,
    asset: str,
    sha256: str,
    size: int,
    download_base: str,
) -> tuple[str, str, str]:
    clean_version = version.strip().removeprefix("v")
    if not SEMVER_RE.match(clean_version):
        raise ValueError(f"version must be valid SemVer, got {version!r}")

    clean_tag = tag.strip()
    if not SEGMENT_RE.match(clean_tag):
        raise ValueError(f"tag contains invalid download path characters: {tag!r}")

    clean_asset = asset.strip()
    if not SEGMENT_RE.match(clean_asset):
        raise ValueError(f"asset contains invalid download path characters: {asset!r}")

    if not target.strip():
        raise ValueError("target key must not be empty")

    clean_sha = sha256.strip().lower()
    if not SHA256_RE.match(clean_sha):
        raise ValueError(f"sha256 must be 64 hex characters, got {sha256!r}")

    if size <= 0:
        raise ValueError(f"size must be positive, got {size}")

    base = download_base.strip().rstrip("/")
    if not base.startswith("https://") and not base.startswith("http://127.0.0.1"):
        raise ValueError(f"download_base must use https://, got {download_base!r}")

    return clean_version, clean_sha, f"{base}/{clean_tag}/{clean_asset}"


def update_v3_feed(
    *,
    feed_path: str,
    version: str,
    tag: str,
    target: str,
    asset: str,
    sha256: str,
    size: int,
    download_base: str = "https://niumaterm-downloads.f32.io",
    release_page_url: str = "",
    release_date: str = "",
    release_notes: str = "",
) -> dict:
    clean_version, clean_sha, download_url = validate_inputs(
        version=version,
        tag=tag,
        target=target,
        asset=asset,
        sha256=sha256,
        size=size,
        download_base=download_base,
    )

    existing: dict = {}
    if os.path.exists(feed_path):
        with open(feed_path, encoding="utf-8") as handle:
            existing = json.load(handle)

    same_release = (
        existing.get("version") == clean_version and existing.get("tag") == tag.strip()
    )
    targets = dict(existing.get("targets", {})) if same_release else {}
    targets[target.strip()] = {
        "url": download_url,
        "sha256": clean_sha,
        "size": int(size),
    }

    resolved_date = release_date.strip()
    if not resolved_date:
        resolved_date = (
            existing.get("releaseDate")
            if same_release and existing.get("releaseDate")
            else datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        )

    resolved_notes = release_notes.strip()
    if not resolved_notes and same_release:
        resolved_notes = str(existing.get("releaseNotes", "")).strip()

    resolved_page = release_page_url.strip()
    if not resolved_page:
        resolved_page = f"https://github.com/f32y/NiumaTerm/releases/tag/{tag.strip()}"

    manifest = {
        "version": clean_version,
        "tag": tag.strip(),
        "releaseDate": resolved_date,
        "releaseNotes": resolved_notes,
        "releasePageUrl": resolved_page,
        "targets": dict(sorted(targets.items())),
    }

    parent = os.path.dirname(os.path.abspath(feed_path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    with open(feed_path, "w", encoding="utf-8", newline="\n") as handle:
        json.dump(manifest, handle, indent=2, ensure_ascii=False)
        handle.write("\n")

    return manifest


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--feed", required=True, help="JSON feed path to create or update")
    parser.add_argument("--version", required=True, help="SemVer release version")
    parser.add_argument("--tag", required=True, help="GitHub release tag")
    parser.add_argument("--target", required=True, help="target key, e.g. windows-x86_64")
    parser.add_argument("--asset", required=True, help="release archive filename")
    parser.add_argument("--sha256", required=True, help="64-character hex SHA-256 digest")
    parser.add_argument("--size", required=True, type=int, help="archive byte size")
    parser.add_argument(
        "--download-base",
        default="https://niumaterm-downloads.f32.io",
        help="base origin for two-segment /<tag>/<asset> downloads",
    )
    parser.add_argument("--release-page-url", default="", help="GitHub release page URL")
    parser.add_argument("--release-date", default="", help="ISO-8601 UTC release timestamp")
    parser.add_argument("--notes-file", default="", help="optional Markdown notes file")
    return parser.parse_args()


def main() -> None:
    args = parse_args()
    notes = ""
    if args.notes_file and os.path.exists(args.notes_file):
        with open(args.notes_file, encoding="utf-8") as handle:
            notes = handle.read()

    update_v3_feed(
        feed_path=args.feed,
        version=args.version,
        tag=args.tag,
        target=args.target,
        asset=args.asset,
        sha256=args.sha256,
        size=args.size,
        download_base=args.download_base,
        release_page_url=args.release_page_url,
        release_date=args.release_date,
        release_notes=notes,
    )


if __name__ == "__main__":
    main()
