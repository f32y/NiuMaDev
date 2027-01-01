#!/usr/bin/env python3
"""Package NiuMaDev for Windows as a portable .zip archive with SHA-256 and JSON metadata.

Builds NiuMaDev.exe and NmdShellExt.dll (unless --skip-build is passed),
compresses a flat zip archive ready for direct download and self-updates,
writes a sha256sum-compatible .sha256 sidecar, and writes a .meta.json file
consumed by the release feed publisher.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import zipfile
from pathlib import Path

from release_version_common import (
    cargo_profile_args,
    prepare_cargo_env,
    resolve_build_version,
    run_cargo_build,
)


def die(message: str) -> None:
    sys.stderr.write(f"error: {message}\n")
    raise SystemExit(1)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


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
        help="release tag used in archive names (default: v<version> or dev)",
    )
    parser.add_argument("--profile", default="release", help="Cargo build profile (default: release)")
    parser.add_argument("--arch", default="x86_64", help="target architecture label (default: x86_64)")
    parser.add_argument("--binary", default="", help="explicit path to NiuMaDev.exe")
    parser.add_argument("--out-dir", default="dist", help="output directory (default: dist)")
    parser.add_argument(
        "--build-only",
        action="store_true",
        help="build NiuMaDev.exe and NmdShellExt.dll without creating the .zip archive",
    )
    parser.add_argument("--skip-build", action="store_true", help="skip cargo build steps")
    parser.add_argument("--locked", action="store_true", help="pass --locked to cargo build")
    parser.add_argument("--offline", action="store_true", help="pass --offline to cargo build")
    args = parser.parse_args()

    if args.build_only and args.skip_build:
        die("--build-only and --skip-build cannot be combined")

    repo_root = Path(__file__).resolve().parent.parent
    try:
        build_ver = resolve_build_version(
            repo_root,
            explicit_version=args.version,
            explicit_tag=args.tag,
        )
    except ValueError as exc:
        die(str(exc))
        raise AssertionError("unreachable")

    clean_version = build_ver.version
    tag = build_ver.tag
    print(f"Version: {clean_version} (tag={tag}, source={build_ver.source})")

    target_root = (
        Path(os.environ["CARGO_TARGET_DIR"])
        if os.environ.get("CARGO_TARGET_DIR")
        else repo_root / "target"
    )

    if not args.skip_build:
        build_env = prepare_cargo_env(build_ver)
        profile_args = cargo_profile_args(
            args.profile,
            locked=args.locked,
            offline=args.offline,
        )
        cargo_args = ["build"]
        if args.profile != "debug":
            # Keep Windows release packaging limited to the selected package feature graph.
            cargo_args.extend(["--config", 'resolver.feature-unification="selected"'])
        cargo_args.extend(["-p", "nmd_app", "-p", "nmd_shell_extension", *profile_args])

        rc = run_cargo_build(cargo_args, cwd=repo_root, env=build_env)
        if rc != 0:
            die(f"cargo build failed with exit code {rc}")

    binary = Path(args.binary) if args.binary.strip() else target_root / args.profile / "NiuMaDev.exe"
    if not binary.is_absolute():
        binary = repo_root / binary
    if not binary.is_file():
        die(f"executable not found at {binary}")

    if args.build_only:
        print(f"Built: {binary}")
        return 0

    package_name = f"NiuMaDev-windows-{args.arch}-{tag}"
    out_path = Path(args.out_dir)
    if not out_path.is_absolute():
        out_path = repo_root / out_path
    out_path.mkdir(parents=True, exist_ok=True)

    zip_path = out_path / f"{package_name}.zip"
    sha_path = out_path / f"{package_name}.zip.sha256"
    meta_path = out_path / f"{package_name}.meta.json"

    binary_dir = binary.parent
    shell_ext_name = "NmdShellExt.dll"
    built_shell_ext = binary_dir / shell_ext_name
    profile_shell_ext = target_root / args.profile / shell_ext_name
    source_shell_ext = built_shell_ext if built_shell_ext.is_file() else profile_shell_ext
    if not source_shell_ext.is_file():
        die(f"required Windows shell extension DLL not found: {shell_ext_name}")

    runtime_sources: list[tuple[str, Path]] = []
    for asset_name in ("conpty.dll", "OpenConsole.exe"):
        built_asset = binary_dir / asset_name
        repo_asset = repo_root / "assets" / "windows" / asset_name
        source_asset = built_asset if built_asset.is_file() else repo_asset
        if not source_asset.is_file():
            die(f"required Windows ConPTY runtime asset not found: {asset_name}")
        runtime_sources.append((asset_name, source_asset))

    if zip_path.exists():
        zip_path.unlink()

    files_to_pack: list[tuple[str, Path]] = [
        ("NiuMaDev.exe", binary),
        (shell_ext_name, source_shell_ext),
        *runtime_sources,
    ]
    third_party_licenses = repo_root / "THIRD_PARTY_LICENSES.md"
    if third_party_licenses.is_file():
        files_to_pack.append(("THIRD_PARTY_LICENSES.md", third_party_licenses))
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for arcname, src in files_to_pack:
            zf.write(src, arcname=arcname)

    digest = sha256_file(zip_path)
    size = zip_path.stat().st_size

    # Write LF line endings so sha256sum -c on Linux runners parses cleanly.
    sha_path.write_bytes(f"{digest}  {package_name}.zip\n".encode("ascii"))

    meta = {
        "target": f"windows-{args.arch}",
        "version": clean_version,
        "tag": tag,
        "asset": f"{package_name}.zip",
        "sha256": digest,
        "size": size,
    }
    with meta_path.open("w", encoding="utf-8", newline="\n") as f:
        f.write(json.dumps(meta, indent=2) + "\n")

    print(f"Packaged: {zip_path} ({size} bytes, sha256={digest})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
