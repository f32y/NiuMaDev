#!/usr/bin/env python3
"""Build the NiuMaDev v3 iOS app for devices and upload to TestFlight (or export .ipa).

Usage:
    python3 scripts/ios-testflight.py             archive and upload
    python3 scripts/ios-testflight.py --no-upload archive and export an .ipa only

Configure NMD_DEVELOPMENT_TEAM and NMD_BUNDLE_ID in mobile/ios/Config/Local.xcconfig
or via environment variables. Optional App Store Connect API key env vars:
    NMD_ASC_KEY_PATH, NMD_ASC_KEY_ID, NMD_ASC_ISSUER_ID
"""

from __future__ import annotations

import argparse
import os
import plistlib
import re
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

TEAM_RE = re.compile(r"^[ \t]*NMD_DEVELOPMENT_TEAM[ \t]*=[ \t]*([A-Z0-9]+)", re.MULTILINE)


def die(message: str) -> None:
    sys.stderr.write(f"error: {message}\n")
    raise SystemExit(1)


def run_checked(cmd: list[str]) -> None:
    proc = subprocess.run(cmd, check=False)
    if proc.returncode != 0:
        raise SystemExit(proc.returncode)


def resolve_team(ios_dir: Path) -> str:
    team = os.environ.get("NMD_DEVELOPMENT_TEAM", "").strip()
    if team:
        return team

    local_xcconfig = ios_dir / "Config" / "Local.xcconfig"
    if local_xcconfig.is_file():
        match = TEAM_RE.search(local_xcconfig.read_text(encoding="utf-8"))
        if match:
            return match.group(1)

    die("no team: set NMD_DEVELOPMENT_TEAM in mobile/ios/Config/Local.xcconfig")
    return ""


def resolve_auth_args() -> list[str]:
    key_path = os.environ.get("NMD_ASC_KEY_PATH", "")
    if not key_path:
        return []

    key_id = os.environ.get("NMD_ASC_KEY_ID", "")
    issuer_id = os.environ.get("NMD_ASC_ISSUER_ID", "")
    if not key_id:
        die("NMD_ASC_KEY_ID is required with NMD_ASC_KEY_PATH")
    if not issuer_id:
        die("NMD_ASC_ISSUER_ID is required with NMD_ASC_KEY_PATH")

    return [
        "-authenticationKeyPath",
        key_path,
        "-authenticationKeyID",
        key_id,
        "-authenticationKeyIssuerID",
        issuer_id,
    ]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--no-upload",
        action="store_true",
        help="archive and export an .ipa locally without uploading to TestFlight",
    )
    args = parser.parse_args()

    root = Path(__file__).resolve().parent.parent
    ios_dir = root / "mobile" / "ios"
    team = resolve_team(ios_dir)
    auth_args = resolve_auth_args()

    build = datetime.now(timezone.utc).strftime("%Y%m%d%H%M")
    work = ios_dir / "build" / f"testflight-{build}"
    archive = work / "NiuMaDev.xcarchive"
    work.mkdir(parents=True, exist_ok=True)

    run_checked(
        [
            "xcodebuild",
            "archive",
            "-project",
            str(ios_dir / "NiuMaDev.xcodeproj"),
            "-scheme",
            "NiuMaDev",
            "-configuration",
            "Release",
            "-destination",
            "generic/platform=iOS",
            "-archivePath",
            str(archive),
            "-allowProvisioningUpdates",
            *auth_args,
            f"CURRENT_PROJECT_VERSION={build}",
        ]
    )

    destination = "export" if args.no_upload else "upload"
    export_options = {
        "method": "app-store-connect",
        "destination": destination,
        "teamID": team,
        "signingStyle": "automatic",
        "manageAppVersionAndBuildNumber": False,
        "testFlightInternalTestingOnly": False,
        "uploadSymbols": True,
    }
    export_plist = work / "ExportOptions.plist"
    with export_plist.open("wb") as fh:
        plistlib.dump(export_options, fh, sort_keys=False)

    run_checked(
        [
            "xcodebuild",
            "-exportArchive",
            "-archivePath",
            str(archive),
            "-exportOptionsPlist",
            str(export_plist),
            "-exportPath",
            str(work / "export"),
            "-allowProvisioningUpdates",
            *auth_args,
        ]
    )

    if args.no_upload:
        print(f"exported build {build} to {work / 'export'}")
    else:
        print(f"uploaded build {build} to TestFlight")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
