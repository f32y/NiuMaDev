#!/usr/bin/env python3
"""Build NiuMaDev.dmg containing NiuMaDev.app, an /Applications link, and Finder layout.

Usage:
    python3 scripts/make-dmg.py <NiuMaDev.app> <out.dmg>   build from recorded layout
    python3 scripts/make-dmg.py --arrange <NiuMaDev.app>   re-record layout on macOS
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

VOLUME_NAME = "NiuMaDev"


def die(message: str, code: int = 1) -> None:
    sys.stderr.write(f"error: {message}\n")
    raise SystemExit(code)


def run_checked(
    cmd: list[str],
    *,
    input_text: str | None = None,
    capture_output: bool = False,
    quiet: bool = False,
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        cmd,
        input=input_text,
        check=False,
        capture_output=capture_output,
        stdout=subprocess.DEVNULL if quiet and not capture_output else None,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if proc.returncode != 0:
        if capture_output and proc.stderr:
            sys.stderr.write(proc.stderr)
        die(f"{' '.join(cmd)} failed with exit code {proc.returncode}")
    return proc


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--arrange",
        action="store_true",
        help="mount a read-write DMG and re-record assets/macos/dmg-DS_Store on macOS",
    )
    parser.add_argument("app", help="path to NiuMaDev.app")
    parser.add_argument("out", nargs="?", default="", help="output .dmg path (required without --arrange)")
    args = parser.parse_args()

    if not args.arrange and not args.out:
        parser.error("out.dmg is required unless --arrange is passed")

    root = Path(__file__).resolve().parent.parent
    layout = root / "assets" / "macos" / "dmg-DS_Store"
    app = Path(args.app)

    with tempfile.TemporaryDirectory(prefix="niumadev-dmg-stage-") as stage_str:
        stage = Path(stage_str)
        bg_dir = stage / ".background"
        bg_dir.mkdir(parents=True, exist_ok=True)

        # Combine 1x and 2x PNGs into a single multi-resolution TIFF for Retina displays.
        run_checked(
            [
                "tiffutil",
                "-cathidpicheck",
                str(root / "assets" / "macos" / "dmg-background.png"),
                str(root / "assets" / "macos" / "dmg-background@2x.png"),
                "-out",
                str(bg_dir / "background.tiff"),
            ],
            quiet=True,
        )

        # Use ditto to preserve extended attributes and nested code signatures.
        run_checked(["ditto", str(app), str(stage / "NiuMaDev.app")])
        os.symlink("/Applications", stage / "Applications")

        if not args.arrange:
            if not layout.is_file():
                die(f"no recorded layout at {layout}; run --arrange first")
            shutil.copy2(layout, stage / ".DS_Store")
            out_path = Path(args.out)
            if out_path.exists():
                out_path.unlink()
            run_checked(
                [
                    "hdiutil",
                    "create",
                    "-srcfolder",
                    str(stage),
                    "-volname",
                    VOLUME_NAME,
                    "-fs",
                    "APFS",
                    "-format",
                    "UDZO",
                    "-imagekey",
                    "zlib-level=9",
                    str(out_path),
                ],
                quiet=True,
            )
            print(args.out)
            return 0

        work = Path("/tmp/NiuMaDev-dmg")
        if work.exists():
            shutil.rmtree(work)
        work.mkdir(parents=True, exist_ok=True)
        rw_dmg = work / "rw.dmg"

        run_checked(
            [
                "hdiutil",
                "create",
                "-srcfolder",
                str(stage),
                "-volname",
                VOLUME_NAME,
                "-fs",
                "APFS",
                "-format",
                "UDRW",
                "-size",
                "200m",
                str(rw_dmg),
            ],
            quiet=True,
        )

        attach_out = run_checked(
            ["hdiutil", "attach", "-readwrite", "-noverify", "-noautoopen", str(rw_dmg)],
            capture_output=True,
        ).stdout
        match = re.search(r"/dev/disk\d+", attach_out)
        if not match:
            die(f"could not find attached device in hdiutil output:\n{attach_out}")
        device = match.group(0)
        mount = Path("/Volumes") / VOLUME_NAME

        try:
            applescript = f'''
tell application "Finder"
    tell disk "{VOLUME_NAME}"
        open
        set current view of container window to icon view
        set toolbar visible of container window to false
        set statusbar visible of container window to false
        set the bounds of container window to {{200, 120, 860, 546}}
        set options to the icon view options of container window
        set arrangement of options to not arranged
        set icon size of options to 128
        set text size of options to 13
        set background picture of options to POSIX file "{mount}/.background/background.tiff"
        set position of item "NiuMaDev.app" of container window to {{165, 155}}
        set position of item "Applications" of container window to {{495, 155}}
        close
        open
        update without registering applications
        delay 3
    end tell
end tell
'''
            run_checked(["osascript"], input_text=applescript)

            ds_store = mount / ".DS_Store"
            if not ds_store.is_file() or b"backgroundImageAlias" not in ds_store.read_bytes():
                die("the window has no background picture; the arrangement did not take")

            shutil.copy2(ds_store, layout)
            if hasattr(os, "sync"):
                os.sync()
        finally:
            subprocess.run(
                ["hdiutil", "detach", device],
                check=False,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )

        if work.exists():
            shutil.rmtree(work)

        print(f"recorded {layout}")
        return 0


if __name__ == "__main__":
    raise SystemExit(main())
