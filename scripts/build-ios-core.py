#!/usr/bin/env python3
"""Build the pure-Rust UniFFI core (crates/mobile) for Xcode and generate Swift FFI bindings.

Output artifacts:
    $BUILT_PRODUCTS_DIR/libnmd_mobile.a
    mobile/ios/NiuMaDevCore/Generated/{NiuMaDevCore.swift,NiuMaDevCoreFFI.h,module.modulemap}
"""

from __future__ import annotations

import argparse
import filecmp
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

PLATFORM_TARGETS = {
    "iphoneos": "aarch64-apple-ios",
    "iphonesimulator": "aarch64-apple-ios-sim",
}


def die(message: str) -> None:
    sys.stderr.write(f"error: {message}\n")
    raise SystemExit(1)


def require_env(name: str) -> str:
    value = os.environ.get(name, "")
    if not value:
        die(f"{name} is unset; run this from the NiuMaDevCore target in Xcode")
    return value


def run_in_login_shell(root: Path, command: list[str]) -> None:
    # Strip Xcode's iOS SDKROOT so proc macros and build scripts link against macOS.
    clean_env: dict[str, str] = {
        "HOME": os.environ.get("HOME", ""),
        "USER": os.environ.get("USER", ""),
        "LOGNAME": os.environ.get("LOGNAME", ""),
        "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
        "DEVELOPER_DIR": os.environ.get("DEVELOPER_DIR", ""),
        "IPHONEOS_DEPLOYMENT_TARGET": os.environ.get("IPHONEOS_DEPLOYMENT_TARGET", "18.0"),
    }
    if os.environ.get("CARGO_NET_OFFLINE"):
        clean_env["CARGO_NET_OFFLINE"] = os.environ["CARGO_NET_OFFLINE"]

    shell = os.environ.get("SHELL") or "/bin/zsh"
    proc = subprocess.run(
        [shell, "-lc", 'cd "$0" && exec "$@"', str(root), *command],
        env=clean_env,
        check=False,
    )
    if proc.returncode != 0:
        raise SystemExit(proc.returncode)


def copy_if_changed(src: Path, dst: Path) -> None:
    if dst.is_file() and filecmp.cmp(src, dst, shallow=False):
        return
    shutil.copy2(src, dst)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.parse_args()

    platform_name = require_env("PLATFORM_NAME")
    configuration = require_env("CONFIGURATION")
    built_products_dir = Path(require_env("BUILT_PRODUCTS_DIR"))

    target = PLATFORM_TARGETS.get(platform_name)
    if not target:
        die(f"unsupported platform {platform_name}")

    if configuration == "Debug":
        profile = "dev"
        profile_dir = "debug"
    else:
        profile = "release"
        profile_dir = "release"

    root = Path(__file__).resolve().parent.parent
    generated = root / "mobile" / "ios" / "NiuMaDevCore" / "Generated"

    run_in_login_shell(
        root,
        [
            "cargo",
            "rustc",
            # Keep iOS isolated from desktop workspace features (such as nmd_remote/host).
            "--config",
            'resolver.feature-unification="selected"',
            "-p",
            "nmd_mobile",
            "--lib",
            "--crate-type",
            "staticlib",
            "--profile",
            profile,
            "--target",
            target,
        ],
    )

    target_root = (
        Path(os.environ["CARGO_TARGET_DIR"])
        if os.environ.get("CARGO_TARGET_DIR")
        else root / "target"
    )
    library = target_root / target / profile_dir / "libnmd_mobile.a"

    built_products_dir.mkdir(parents=True, exist_ok=True)
    copy_if_changed(library, built_products_dir / "libnmd_mobile.a")

    stamp = generated / ".stamp"
    if stamp.is_file() and stamp.stat().st_mtime > library.stat().st_mtime:
        return 0

    with tempfile.TemporaryDirectory(prefix="niumadev-uniffi-") as scratch_str:
        scratch = Path(scratch_str)
        run_in_login_shell(
            root,
            [
                "cargo",
                "run",
                "-q",
                "-p",
                "uniffi-bindgen",
                "--",
                "generate",
                "--metadata-no-deps",
                "--library",
                str(library),
                "--language",
                "swift",
                "--out-dir",
                str(scratch),
            ],
        )

        (scratch / "NiuMaDevCoreFFI.modulemap").rename(scratch / "module.modulemap")

        generated.mkdir(parents=True, exist_ok=True)
        for filename in ("NiuMaDevCore.swift", "NiuMaDevCoreFFI.h", "module.modulemap"):
            copy_if_changed(scratch / filename, generated / filename)

    stamp.touch()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
