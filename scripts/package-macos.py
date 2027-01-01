#!/usr/bin/env python3
"""Build NiuMaDev for macOS and assemble NiuMaDev.app with Sparkle.framework.

Builds NiuMaDev via Cargo (unless --skip-build is passed) and packages
NiuMaDev.app (unless --build-only is passed). Version resolution checks
explicit --version first, then an exact vx.y.z tag on HEAD, and otherwise
falls back to an unstamped dev build (0.1.0).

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

from release_version_common import (
    DEV_BUILD_LABEL,
    cargo_profile_args,
    prepare_cargo_env,
    resolve_build_version,
    run_cargo_build,
)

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


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--version",
        default="",
        help="SemVer version to stamp (default: HEAD vx.y.z tag if present, otherwise dev build)",
    )
    parser.add_argument(
        "--tag",
        default="",
        help="release tag used for NMDVersionLabel (default: v<version> or Dev Build)",
    )
    parser.add_argument("--label", default="", help="explicit NMDVersionLabel override")
    parser.add_argument("--profile", default="release", help="Cargo profile directory (default: release)")
    parser.add_argument("--binary", default="", help="explicit path to built NiuMaDev executable")
    parser.add_argument(
        "--out-dir",
        "--out",
        dest="out_dir",
        default="dist",
        help="output directory for NiuMaDev.app (default: dist)",
    )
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
    parser.add_argument(
        "--build-only",
        action="store_true",
        help="build the NiuMaDev binary without assembling NiuMaDev.app",
    )
    parser.add_argument("--skip-build", action="store_true", help="skip cargo build steps")
    parser.add_argument("--locked", action="store_true", help="pass --locked to cargo build")
    parser.add_argument("--offline", action="store_true", help="pass --offline to cargo build")
    args = parser.parse_args()

    if args.build_only and args.skip_build:
        die("--build-only and --skip-build cannot be combined")

    root = Path(__file__).resolve().parent.parent
    min_macos = "13.0"

    try:
        build_ver = resolve_build_version(
            root,
            explicit_version=args.version,
            explicit_tag=args.tag,
        )
    except ValueError as exc:
        die(str(exc))
        raise AssertionError("unreachable")

    print(f"Version: {build_ver.version} (tag={build_ver.tag}, source={build_ver.source})")

    target_root = (
        Path(os.environ["CARGO_TARGET_DIR"])
        if os.environ.get("CARGO_TARGET_DIR")
        else root / "target"
    )

    if not args.skip_build:
        extra_env: dict[str, str] = {}
        if not os.environ.get("MACOSX_DEPLOYMENT_TARGET"):
            # Match CI's deployment target so locally built binaries link against macOS 13+ APIs.
            extra_env["MACOSX_DEPLOYMENT_TARGET"] = min_macos

        build_env = prepare_cargo_env(build_ver, extra_env=extra_env)
        profile_args = cargo_profile_args(
            args.profile,
            locked=args.locked,
            offline=args.offline,
        )
        cargo_args = ["build"]
        if args.profile != "debug":
            # Keep macOS release packaging limited to the selected package feature graph.
            cargo_args.extend(["--config", 'resolver.feature-unification="selected"'])
        cargo_args.extend(["-p", "nmd_app", "--bin", "NiuMaDev", *profile_args])

        rc = run_cargo_build(cargo_args, cwd=root, env=build_env)
        if rc != 0:
            die(f"cargo build failed with exit code {rc}")

    binary = Path(args.binary) if args.binary.strip() else target_root / args.profile / "NiuMaDev"
    if not binary.is_absolute():
        binary = root / binary
    if not binary.is_file() or not os.access(binary, os.X_OK):
        die(f"no executable at {binary}; build it first")

    if args.build_only:
        print(f"Built: {binary}")
        return 0

    archs_raw = run_checked(["lipo", "-archs", str(binary)], capture_output=True).stdout.strip()
    if "arm64" not in archs_raw.split():
        die(f"{binary} is {archs_raw}; an arm64 slice is required")

    # CFBundleShortVersionString must start with numeric dotted components;
    # strip prerelease/build suffixes while keeping the full label in NMDVersionLabel.
    short_version = re.sub(r"[-+].*$", "", build_ver.version)
    version_label = (
        args.label.strip()
        or args.tag.strip()
        or (DEV_BUILD_LABEL if build_ver.is_dev else build_ver.tag)
    )

    out_dir = Path(args.out_dir)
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

    print(args.out_dir.rstrip("/") + "/NiuMaDev.app")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
