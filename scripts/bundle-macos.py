#!/usr/bin/env python3
"""Assemble NiuMaDev.app around a built macOS binary and Sparkle.framework.

The signing identity defaults to `-` (ad-hoc) for local testing. Distribution
builds re-sign with a Developer ID identity and notarize before shipping.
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

from release_version_common import resolve_version_from_git_tag

ICONSET_SPECS = (
    (16, "16x16"),
    (32, "16x16@2x"),
    (32, "32x32"),
    (64, "32x32@2x"),
    (128, "128x128"),
    (256, "128x128@2x"),
    (256, "256x256"),
    (512, "256x256@2x"),
    (512, "512x512"),
    (1024, "512x512@2x"),
)


def die(message: str) -> None:
    sys.stderr.write(f"error: {message}\n")
    raise SystemExit(1)


def run_checked(
    cmd: list[str],
    *,
    capture_output: bool = False,
    quiet: bool = False,
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        cmd,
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


def resolve_default_version(repo_root: Path) -> str:
    try:
        return resolve_version_from_git_tag(repo_root)
    except RuntimeError as exc:
        die(str(exc))
        raise AssertionError("unreachable")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", default="release", help="Cargo profile directory (default: release)")
    parser.add_argument("--binary", default="", help="path to built NiuMaDev executable")
    parser.add_argument("--out", default="dist", help="output directory for NiuMaDev.app (default: dist)")
    parser.add_argument(
        "--identifier",
        default=os.environ.get("NMD_BUNDLE_ID", "io.f32.NiuMaDev"),
        help="CFBundleIdentifier (default: NMD_BUNDLE_ID or io.f32.NiuMaDev)",
    )
    parser.add_argument(
        "--icon",
        default="assets/macos/AppIcon.icns",
        help="path to .icns or source PNG icon",
    )
    parser.add_argument("--sign", default="-", help="codesign identity (default: -)")
    parser.add_argument("--version", default="", help="CFBundleShortVersionString override")
    parser.add_argument("--label", default="", help="NMDVersionLabel override")
    args = parser.parse_args()

    root = Path(__file__).resolve().parent.parent
    min_macos = "13.0"

    target_root = (
        Path(os.environ["CARGO_TARGET_DIR"])
        if os.environ.get("CARGO_TARGET_DIR")
        else root / "target"
    )
    binary = Path(args.binary) if args.binary else target_root / args.profile / "NiuMaDev"
    if not binary.is_absolute():
        binary = root / binary
    if not binary.is_file() or not os.access(binary, os.X_OK):
        die(f"no executable at {binary}; build it first")

    archs_raw = run_checked(["lipo", "-archs", str(binary)], capture_output=True).stdout.strip()
    if "arm64" not in archs_raw.split():
        die(f"{binary} is {archs_raw}; an arm64 slice is required")

    # CFBundleShortVersionString must start with numeric dotted components;
    # strip prerelease/build suffixes while keeping the full label in NMDVersionLabel.
    env_version = os.environ.get("NIUMADEV_VERSION", "").strip()
    release_version = (
        ""
        if (args.version and (args.label or env_version))
        else resolve_default_version(root)
    )
    raw_version = args.version or env_version or release_version
    short_version = re.sub(r"[-+].*$", "", raw_version.removeprefix("v"))
    version_label = args.label or env_version or f"v{release_version}"

    out_dir = Path(args.out)
    if not out_dir.is_absolute():
        out_dir = root / out_dir
    app = out_dir / "NiuMaDev.app"
    if app.exists():
        shutil.rmtree(app)

    contents = app / "Contents"
    macos_dir = contents / "MacOS"
    resources_dir = contents / "Resources"
    frameworks_dir = contents / "Frameworks"
    macos_dir.mkdir(parents=True, exist_ok=True)
    resources_dir.mkdir(parents=True, exist_ok=True)

    icon_path = Path(args.icon)
    if not icon_path.is_absolute():
        icon_path = root / icon_path
    if not icon_path.is_file():
        die(f"no icon file at {icon_path}")

    dest_icns = resources_dir / "AppIcon.icns"
    if icon_path.suffix == ".icns":
        shutil.copy2(icon_path, dest_icns)
    else:
        with tempfile.TemporaryDirectory(prefix="niumadev-iconset-") as tmp_str:
            iconset = Path(tmp_str) / "AppIcon.iconset"
            iconset.mkdir()
            for pixels, name in ICONSET_SPECS:
                run_checked(
                    [
                        "sips",
                        "-z",
                        str(pixels),
                        str(pixels),
                        str(icon_path),
                        "--out",
                        str(iconset / f"icon_{name}.png"),
                    ],
                    quiet=True,
                )
            run_checked(["iconutil", "--convert", "icns", "--output", str(dest_icns), str(iconset)])

    shutil.copy2(binary, macos_dir / "NiuMaDev")

    third_party_licenses = root / "THIRD_PARTY_LICENSES.md"
    if third_party_licenses.is_file():
        shutil.copy2(third_party_licenses, resources_dir / "THIRD_PARTY_LICENSES.md")

    framework = binary.parent / "Sparkle.framework"
    if not framework.is_dir():
        die(f"no Sparkle.framework beside {binary}; build first")
    frameworks_dir.mkdir(parents=True, exist_ok=True)
    # Preserve Versions/Current symlinks sealed by Sparkle's code signature.
    dest_framework = frameworks_dir / "Sparkle.framework"
    run_checked(["ditto", str(framework), str(dest_framework)])
    # Unsandboxed desktop apps do not use Sparkle's XPC services.
    xpc_dir = dest_framework / "Versions" / "B" / "XPCServices"
    if xpc_dir.exists():
        shutil.rmtree(xpc_dir)

    plist_template = (root / "assets" / "macos" / "Info.plist").read_text(encoding="utf-8")
    rendered_plist = (
        plist_template.replace("@@BUNDLE_ID@@", args.identifier)
        .replace("@@SHORT_VERSION@@", short_version)
        .replace("@@VERSION_LABEL@@", version_label)
        .replace("@@MIN_MACOS@@", min_macos)
    )
    dest_plist = contents / "Info.plist"
    with dest_plist.open("w", encoding="utf-8", newline="\n") as f:
        f.write(rendered_plist)
    run_checked(["plutil", "-lint", str(dest_plist)], quiet=True)

    (contents / "PkgInfo").write_bytes(b"APPL????")

    sign_proc = subprocess.run(
        ["codesign", "--force", "--sign", args.sign, "--timestamp=none", str(app)],
        check=False,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if sign_proc.returncode != 0:
        run_checked(["codesign", "--force", "--sign", args.sign, str(app)])
    run_checked(["codesign", "--verify", "--strict", str(app)])

    print(args.out.rstrip("/") + "/NiuMaDev.app")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
